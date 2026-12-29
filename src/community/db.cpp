#include "db.hpp"

#include <sqlite3.h>

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <iostream>
#include <random>
#include <set>
#include <string>
#include <unordered_map>
#include <vector>

namespace chatproj {

namespace {

int64_t now_seconds() {
    return std::chrono::duration_cast<std::chrono::seconds>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
}

// Central shipped renames on this day (unix seconds, 2026-10-15 00:00 UTC).
// A name renamed away from is reserved for 14 days, so until 14 days after
// it no account but its holder can carry a name, and a claim by name
// reaches the account that left the row. After that a newcomer could
// register a legacy member's old name and inherit their row.
constexpr int64_t kRenamesShippedAt = 1792022400;
constexpr int64_t kNameReservation = 14 * 24 * 3600;

// Crockford base32 alphabet (no I, L, O, U) for human-friendly invite codes.
constexpr char kBase32[] = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

std::string random_invite_code() {
    std::random_device rd;
    std::uniform_int_distribution<int> dist(0, 31);
    std::string code;
    code.reserve(10);
    for (int i = 0; i < 10; ++i) {
        code.push_back(kBase32[dist(rd)]);
    }
    return code;
}

// Prepared-statement cache. Every query used to be sqlite3_prepare_v2'd on
// each call (a full SQL parse + planner pass), which made has_permission()
// — two statements, called once per online user per roster broadcast and
// soon once per CHANNEL_MSG — the dominant DB cost. Statements are cached
// by SQL text and handed out to Stmt; a statement that is already checked
// out (the same SQL used in a nested scope) falls back to a one-off
// prepare, so reuse can never alias a live cursor. All access happens
// under CommunityDb::mutex_ (one DB per process), and the cache is
// finalized before sqlite3_close in ~CommunityDb.
struct StmtCache {
    struct Entry { sqlite3_stmt* stmt; bool in_use; };
    std::unordered_map<std::string, Entry> by_sql;
    static constexpr size_t kMaxEntries = 512;

    void finalize_all() {
        for (auto& [sql, e] : by_sql) sqlite3_finalize(e.stmt);
        by_sql.clear();
    }
};
StmtCache& stmt_cache() {
    static StmtCache c;
    return c;
}

// Scoped sqlite3_stmt — checked out of the cache (or prepared) on
// construction; reset + released (or finalized) on destruction.
struct Stmt {
    sqlite3_stmt* s = nullptr;
    sqlite3* db = nullptr;
    StmtCache::Entry* cached = nullptr;

    Stmt(sqlite3* d, const char* sql) : db(d) {
        auto& cache = stmt_cache();
        auto it = cache.by_sql.find(sql);
        if (it != cache.by_sql.end() && !it->second.in_use) {
            cached = &it->second;
            cached->in_use = true;
            s = cached->stmt;
            return;
        }
        if (sqlite3_prepare_v2(db, sql, -1, &s, nullptr) != SQLITE_OK) {
            std::cerr << "[DB] prepare failed for \"" << sql << "\": "
                      << sqlite3_errmsg(db) << "\n";
            s = nullptr;
            return;
        }
        if (it == cache.by_sql.end() && cache.by_sql.size() < StmtCache::kMaxEntries) {
            auto ins = cache.by_sql.emplace(sql, StmtCache::Entry{s, true});
            cached = &ins.first->second;
        }
    }
    ~Stmt() {
        if (!s) return;
        if (cached) {
            sqlite3_reset(s);
            sqlite3_clear_bindings(s);
            cached->in_use = false;
        } else {
            sqlite3_finalize(s);
        }
    }
    Stmt(const Stmt&) = delete;
    Stmt& operator=(const Stmt&) = delete;

    void bind_text(int i, const std::string& v) {
        sqlite3_bind_text(s, i, v.c_str(), -1, SQLITE_TRANSIENT);
    }
    void bind_int(int i, int v) { sqlite3_bind_int(s, i, v); }
    void bind_int64(int i, int64_t v) { sqlite3_bind_int64(s, i, v); }
    // Empty = NULL so a plaintext row never stores an empty blob.
    void bind_blob_or_null(int i, const std::string& v) {
        if (v.empty()) sqlite3_bind_null(s, i);
        else sqlite3_bind_blob(s, i, v.data(), static_cast<int>(v.size()), SQLITE_TRANSIENT);
    }

    int step() { return sqlite3_step(s); }

    std::string col_text(int i) const {
        const unsigned char* t = sqlite3_column_text(s, i);
        return t ? std::string(reinterpret_cast<const char*>(t)) : std::string();
    }
    int64_t col_int64(int i) const { return sqlite3_column_int64(s, i); }
    int col_int(int i) const { return sqlite3_column_int(s, i); }
    std::string col_blob(int i) const {
        const void* p = sqlite3_column_blob(s, i);
        const int n = sqlite3_column_bytes(s, i);
        return (p && n > 0) ? std::string(static_cast<const char*>(p), static_cast<size_t>(n)) : std::string();
    }
};

bool exec_sql(sqlite3* db, const char* sql) {
    char* err = nullptr;
    if (sqlite3_exec(db, sql, nullptr, nullptr, &err) != SQLITE_OK) {
        std::cerr << "[DB] exec failed: \"" << sql << "\": "
                  << (err ? err : "?") << "\n";
        if (err) sqlite3_free(err);
        return false;
    }
    return true;
}

} // namespace

CommunityDb::CommunityDb() = default;

CommunityDb::~CommunityDb() {
    if (db_) {
        stmt_cache().finalize_all();
        sqlite3_close(db_);
        db_ = nullptr;
    }
}

bool CommunityDb::open(const std::string& path,
                       const std::string& owner_username,
                       const std::string& server_name,
                       const std::string& server_description) {
    std::lock_guard<std::mutex> lock(mutex_);

    if (sqlite3_open(path.c_str(), &db_) != SQLITE_OK) {
        std::cerr << "[DB] Failed to open " << path << ": "
                  << (db_ ? sqlite3_errmsg(db_) : "?") << "\n";
        return false;
    }

    // Reasonable defaults for a small embedded DB.
    exec_sql(db_, "PRAGMA journal_mode=WAL;");
    exec_sql(db_, "PRAGMA foreign_keys=ON;");
    exec_sql(db_, "PRAGMA synchronous=NORMAL;");
    // Wait (retrying) up to 2 s for the write lock instead of failing
    // instantly with SQLITE_BUSY. All in-process access is already
    // serialized by mutex_, so this only matters when a SECOND process
    // touches the file (operator sqlite3 CLI, a backup / WAL-copy tool):
    // without it, BEGIN IMMEDIATE (and even single writes) would fail on
    // sight, and an unchecked BEGIN then degraded into autocommit partial
    // writes (DB1). Paired with begin_tx_() below.
    sqlite3_busy_timeout(db_, 2000);

    init_schema_();
    seed_if_empty_(owner_username, server_name, server_description);
    ensure_legacy_claims_deadline_();
    // Versioned, one-shot: a no-op once the DB has been stamped with the
    // current seed version (see ensure_default_channels_). It used to run
    // INSERT OR IGNORE on every boot, which resurrected any default
    // channel an operator had deleted via CHANNEL_DELETE_REQ.
    ensure_default_channels_();
    // Existing DBs may pre-date the text-above-voice ordering invariant.
    normalize_channel_order_();
    // ...and the "synced only under a syncing category" one (v12).
    enforce_sync_invariant_unlocked_();
    try { owner_cache_ = std::stoll(get_meta_("owner_uid")); } catch (...) { owner_cache_ = 0; }
    return true;
}

namespace { bool column_exists(sqlite3* db, const char* table, const char* column); }

void CommunityDb::init_schema_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS server_meta ("
        "  key TEXT PRIMARY KEY,"
        "  value TEXT NOT NULL"
        ");");
    // The version this DB was at before this boot's migrations (0 = fresh).
    const int prior_version = std::atoi(get_meta_("schema_version").c_str());

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS members ("
        "  username TEXT PRIMARY KEY,"
        "  joined_at INTEGER NOT NULL,"
        "  nickname TEXT NOT NULL DEFAULT ''"
        ");");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS invites ("
        "  code TEXT PRIMARY KEY,"
        "  created_by TEXT NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  expires_at INTEGER NOT NULL DEFAULT 0,"
        "  max_uses INTEGER NOT NULL DEFAULT 0,"
        "  uses INTEGER NOT NULL DEFAULT 0"
        ");");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS channels ("
        "  id TEXT PRIMARY KEY,"
        "  name TEXT NOT NULL,"
        "  type INTEGER NOT NULL DEFAULT 0,"
        "  position INTEGER NOT NULL DEFAULT 0,"
        "  voice_bitrate_kbps INTEGER NOT NULL DEFAULT 0"
        ");");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS bans ("
        "  username TEXT PRIMARY KEY,"
        "  banned_at INTEGER NOT NULL,"
        "  banned_by TEXT NOT NULL DEFAULT '',"
        "  reason TEXT NOT NULL DEFAULT ''"
        ");");

    // --- v2 schema additions: persistent messages + per-channel retention ---
    migrate_to_v2_();

    // --- v5: roles + permissions ---
    migrate_to_v5_roles_();

    // --- v6: per-channel overwrites + v2 permission bits ---
    migrate_to_v6_overwrites_();

    // --- v7: timeouts, server voice flags, ban expiry, slowmode, audit log ---
    migrate_to_v7_moderation_();

    // --- v8: stable user ids (Theme A) ---
    migrate_to_v8_uid_();

    // --- v9: encrypted text channels (spec 2026-09-04) ---
    migrate_to_v9_e2ee_();

    // --- v10: upload activity, so the abandoned-upload sweep goes by idle time ---
    migrate_to_v10_upload_activity_();

    // --- v11: permissions v3 (new bits, voice-mod split, peers, category sync) ---
    migrate_to_v11_permissions_v3_();

    // --- v12: per-category sync switch (off = visual grouping only) ---
    migrate_to_v12_category_sync_(prior_version);

    // --- v13: channel topics + personal invites ---
    migrate_to_v13_topics_invites_();

    // --- v14: message search (FTS index) + sender uids ---
    migrate_to_v14_search_();

    // --- v15: users by uid ---
    migrate_to_v15_uid_keys_();

    // --- v16: the token that last named each member (renames) ---
    migrate_to_v16_name_iat_();

    // --- v17: key checks + refused key senders (review S14) ---
    migrate_to_v17_key_checks_();

    // --- v18: threads & forum channels ---
    migrate_to_v18_threads_forums_();

    // --- v19: mentions, role mentionable, channel read cursors ---
    migrate_to_v19_notifications_();

    // --- v20: message reactions + permissions ---
    migrate_to_v20_reactions_();

    // --- v21: community soundboards ---
    migrate_to_v21_soundboard_();

    // --- v22: community server-side clipping & clips gallery ---
    migrate_to_v22_clips_();

    // --- v23: voice channel user limits ---
    migrate_to_v23_voice_user_limit_();
}

void CommunityDb::migrate_to_v17_key_checks_() {
    // Key escrow (review S14): each epoch's key check, which every blob's key
    // must match (older epochs have none), the senders a member refused as
    // having escrowed bad blobs to them, and the rotations owed after a
    // removal (they used to live in memory, lost on a restart or when no
    // holder was online to rotate).
    if (!column_exists(db_, "channel_key_epochs", "key_check")) {
        if (!exec_sql(db_, "ALTER TABLE channel_key_epochs ADD COLUMN key_check BLOB;")) {
            std::cerr << "[DB] v17 (channel_key_epochs.key_check) migration failed\n";
            return;
        }
    }
    if (!exec_sql(db_,
            "CREATE TABLE IF NOT EXISTS channel_key_refusals ("
            "  channel_id TEXT NOT NULL,"
            "  recipient_uid INTEGER NOT NULL,"
            "  sender_uid INTEGER NOT NULL,"
            "  created_at INTEGER NOT NULL,"
            "  PRIMARY KEY (channel_id, recipient_uid, sender_uid)"
            ");")) {
        std::cerr << "[DB] v17 (channel_key_refusals) migration failed\n";
        return;
    }
    if (!exec_sql(db_,
            "CREATE TABLE IF NOT EXISTS channel_key_rotations ("
            "  channel_id TEXT PRIMARY KEY,"
            "  due_since INTEGER NOT NULL"
            ");")) {
        std::cerr << "[DB] v17 (channel_key_rotations) migration failed\n";
        return;
    }
    set_meta_("schema_version", "17");
}

void CommunityDb::migrate_to_v16_name_iat_() {
    // Renames (uid design, stage 5): a member's name follows the newest
    // token. Tokens live 24 h, so a device that kept one across a rename
    // must not rename the member back.
    if (!column_exists(db_, "members", "name_iat")) {
        if (!exec_sql(db_, "ALTER TABLE members ADD COLUMN name_iat INTEGER NOT NULL DEFAULT 0;")) {
            std::cerr << "[DB] v16 (members.name_iat) migration failed\n";
            return;
        }
    }
    set_meta_("schema_version", "16");
}

void CommunityDb::migrate_to_v15_uid_keys_() {
    // Users by uid (docs/superpowers/specs/2026-10-15-uid-identity-design.md):
    // every table that named a user by username is keyed by the account uid,
    // so a rename never orphans a row and a later holder of a name inherits
    // nothing. Names stay only where they mean "the name at the time"
    // (message and key-blob senders, which a v1 envelope binds; the audit
    // log, as history).
    //
    // A name with no known uid (a member who hasn't connected since uids
    // reached this server, a name-only ban, …) gets a negative placeholder,
    // recorded in legacy_claims; the first token with that name claims it
    // (claim_legacy). One transaction: a failure leaves v14 intact.
    if (column_exists(db_, "members", "username") && !column_exists(db_, "member_roles", "uid")) {
        if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;   // DB1
        auto run = [&](const char* sql) { return exec_sql(db_, sql); };
        bool ok =
            // Name → uid: known uids first (members win over bans)...
            run("CREATE TEMP TABLE uid_map (username TEXT PRIMARY KEY, uid INTEGER NOT NULL);") &&
            run("INSERT OR IGNORE INTO uid_map SELECT username, uid FROM members WHERE uid > 0;") &&
            run("INSERT OR IGNORE INTO uid_map SELECT username, uid FROM bans WHERE uid > 0;") &&
            // ...then a placeholder for every other name any table holds.
            run("CREATE TEMP TABLE legacy_names (username TEXT PRIMARY KEY);") &&
            run("INSERT OR IGNORE INTO legacy_names "
                "SELECT username FROM members WHERE uid <= 0 "
                "UNION SELECT username FROM bans WHERE uid <= 0 "
                "UNION SELECT username FROM member_roles "
                "UNION SELECT target_id FROM channel_overwrites WHERE target_type = 1 "
                "UNION SELECT created_by FROM invites WHERE created_by <> '' "
                "UNION SELECT for_user FROM invites WHERE for_user <> '' "
                "UNION SELECT uploader FROM attachments WHERE uploader IS NOT NULL AND uploader <> '' "
                "UNION SELECT recipient FROM channel_key_blobs "
                "UNION SELECT sender FROM channel_key_blobs "
                "UNION SELECT created_by FROM channel_key_epochs "
                "UNION SELECT sender FROM messages WHERE sender_uid = 0 "
                "UNION SELECT value FROM server_meta WHERE key = 'owner' AND value <> '';") &&
            run("DELETE FROM legacy_names WHERE username IN (SELECT username FROM uid_map);") &&
            run("INSERT INTO uid_map SELECT username, -ROW_NUMBER() OVER (ORDER BY username) FROM legacy_names;") &&

            // members: uid primary key; the name is the latest seen.
            run("CREATE TABLE members_v15 ("
                "  uid INTEGER PRIMARY KEY,"
                "  username TEXT NOT NULL,"
                "  joined_at INTEGER NOT NULL,"
                "  nickname TEXT NOT NULL DEFAULT '',"
                "  timed_out_until INTEGER NOT NULL DEFAULT 0,"
                "  server_muted INTEGER NOT NULL DEFAULT 0,"
                "  server_deafened INTEGER NOT NULL DEFAULT 0"
                ");") &&
            run("INSERT OR IGNORE INTO members_v15 "
                "SELECT CASE WHEN m.uid > 0 THEN m.uid "
                "            ELSE (SELECT uid FROM uid_map WHERE username = m.username) END, "
                "       m.username, m.joined_at, m.nickname, m.timed_out_until, m.server_muted, m.server_deafened "
                "FROM members m ORDER BY m.joined_at ASC;") &&
            run("DROP TABLE members;") &&
            run("ALTER TABLE members_v15 RENAME TO members;") &&
            run("CREATE INDEX idx_members_username ON members(username);") &&

            // member_roles: (uid, role_id), members only.
            run("CREATE TABLE member_roles_v15 ("
                "  uid INTEGER NOT NULL,"
                "  role_id INTEGER NOT NULL,"
                "  PRIMARY KEY (uid, role_id)"
                ");") &&
            run("INSERT OR IGNORE INTO member_roles_v15 "
                "SELECT u.uid, mr.role_id FROM member_roles mr JOIN uid_map u ON u.username = mr.username "
                "WHERE u.uid IN (SELECT uid FROM members);") &&
            run("DROP TABLE member_roles;") &&
            run("ALTER TABLE member_roles_v15 RENAME TO member_roles;") &&
            run("CREATE INDEX idx_member_roles_role ON member_roles(role_id);") &&

            // Member overwrites: target_id becomes the uid in decimal (role
            // rows already hold the role id that way), members only.
            run("CREATE TEMP TABLE member_overwrites AS "
                "SELECT o.channel_id, CAST(u.uid AS TEXT) AS target_id, o.allow, o.deny "
                "FROM channel_overwrites o JOIN uid_map u ON u.username = o.target_id "
                "WHERE o.target_type = 1 AND u.uid IN (SELECT uid FROM members);") &&
            run("DELETE FROM channel_overwrites WHERE target_type = 1;") &&
            run("INSERT OR IGNORE INTO channel_overwrites(channel_id, target_type, target_id, allow, deny) "
                "SELECT channel_id, 1, target_id, allow, deny FROM member_overwrites;") &&

            // bans: uid primary key; a name-only ban keeps its placeholder
            // and matches by name until claimed.
            run("CREATE TABLE bans_v15 ("
                "  uid INTEGER PRIMARY KEY,"
                "  username TEXT NOT NULL,"
                "  banned_at INTEGER NOT NULL,"
                "  banned_by_uid INTEGER NOT NULL DEFAULT 0,"
                "  banned_by TEXT NOT NULL DEFAULT '',"
                "  reason TEXT NOT NULL DEFAULT '',"
                "  expires_at INTEGER NOT NULL DEFAULT 0"
                ");") &&
            run("INSERT OR IGNORE INTO bans_v15 "
                "SELECT CASE WHEN b.uid > 0 THEN b.uid "
                "            ELSE (SELECT uid FROM uid_map WHERE username = b.username) END, "
                "       b.username, b.banned_at, "
                "       COALESCE((SELECT uid FROM uid_map WHERE username = b.banned_by), 0), "
                "       b.banned_by, b.reason, b.expires_at "
                "FROM bans b;") &&
            run("DROP TABLE bans;") &&
            run("ALTER TABLE bans_v15 RENAME TO bans;") &&
            run("CREATE INDEX idx_bans_username ON bans(username) WHERE uid < 0;") &&

            // invites: creator / personal recipient by uid (the names stay
            // as they were when the invite was made).
            run("ALTER TABLE invites ADD COLUMN created_by_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("ALTER TABLE invites ADD COLUMN for_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("UPDATE invites SET created_by_uid = "
                "COALESCE((SELECT uid FROM uid_map WHERE username = invites.created_by), 0);") &&
            run("UPDATE invites SET for_uid = (SELECT uid FROM uid_map WHERE username = invites.for_user) "
                "WHERE for_user <> '';") &&

            // Uploads by uid.
            run("ALTER TABLE attachments ADD COLUMN uploader_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("UPDATE attachments SET uploader_uid = "
                "COALESCE((SELECT uid FROM uid_map WHERE username = attachments.uploader), 0) "
                "WHERE uploader IS NOT NULL AND uploader <> '';") &&

            // Key escrow: epochs and blobs by uid; a blob keeps the names it
            // was sealed under.
            run("ALTER TABLE channel_key_epochs ADD COLUMN created_by_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("UPDATE channel_key_epochs SET created_by_uid = "
                "COALESCE((SELECT uid FROM uid_map WHERE username = channel_key_epochs.created_by), 0);") &&
            run("CREATE TABLE channel_key_blobs_v15 ("
                "  channel_id TEXT NOT NULL,"
                "  epoch INTEGER NOT NULL,"
                "  recipient_uid INTEGER NOT NULL,"
                "  recipient TEXT NOT NULL,"
                "  sender_uid INTEGER NOT NULL,"
                "  sender TEXT NOT NULL,"
                "  blob BLOB NOT NULL,"
                "  created_at INTEGER NOT NULL,"
                "  PRIMARY KEY (channel_id, epoch, recipient_uid)"
                ");") &&
            run("INSERT OR IGNORE INTO channel_key_blobs_v15 "
                "SELECT b.channel_id, b.epoch, r.uid, b.recipient, s.uid, b.sender, b.blob, b.created_at "
                "FROM channel_key_blobs b "
                "JOIN uid_map r ON r.username = b.recipient "
                "JOIN uid_map s ON s.username = b.sender;") &&
            run("DROP TABLE channel_key_blobs;") &&
            run("ALTER TABLE channel_key_blobs_v15 RENAME TO channel_key_blobs;") &&
            run("CREATE INDEX idx_channel_key_blobs_recipient ON channel_key_blobs(recipient_uid, channel_id);") &&

            // Messages v14 couldn't place.
            run("UPDATE messages SET sender_uid = (SELECT uid FROM uid_map WHERE username = messages.sender) "
                "WHERE sender_uid = 0;") &&

            // Audit: uids next to the names (history keeps the names).
            run("ALTER TABLE audit_log ADD COLUMN actor_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("ALTER TABLE audit_log ADD COLUMN target_uid INTEGER NOT NULL DEFAULT 0;") &&
            run("UPDATE audit_log SET actor_uid = "
                "COALESCE((SELECT uid FROM uid_map WHERE username = audit_log.actor), 0);") &&

            // The owner.
            run("INSERT OR REPLACE INTO server_meta(key, value) "
                "SELECT 'owner_uid', CAST(uid AS TEXT) FROM uid_map "
                "WHERE username = (SELECT value FROM server_meta WHERE key = 'owner');") &&
            run("DELETE FROM server_meta WHERE key = 'owner';") &&

            // What's left to claim.
            run("CREATE TABLE legacy_claims ("
                "  username TEXT PRIMARY KEY,"
                "  uid INTEGER NOT NULL UNIQUE"
                ");") &&
            run("INSERT INTO legacy_claims SELECT username, uid FROM uid_map WHERE uid < 0;") &&
            run("INSERT OR REPLACE INTO server_meta(key, value) "
                "SELECT 'next_placeholder', CAST(COALESCE(MIN(uid), 0) - 1 AS TEXT) FROM legacy_claims;");
        int64_t placeholders = 0;
        if (ok) {
            Stmt q(db_, "SELECT COUNT(*) FROM legacy_claims;");
            if (q.s && q.step() == SQLITE_ROW) placeholders = q.col_int64(0);
        }
        exec_sql(db_, "DROP TABLE IF EXISTS temp.uid_map;");
        exec_sql(db_, "DROP TABLE IF EXISTS temp.legacy_names;");
        exec_sql(db_, "DROP TABLE IF EXISTS temp.member_overwrites;");
        exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
        if (!ok) {
            std::cerr << "[DB] v15 (users by uid) migration failed; rolled back\n";
            return;
        }
        std::cout << "[DB] v15: users keyed by uid (" << placeholders
                  << " legacy names left to claim)\n";
    }
    set_meta_("schema_version", "15");
}

int64_t CommunityDb::next_placeholder_unlocked_() {
    int64_t next = -1;
    const std::string v = get_meta_("next_placeholder");
    if (!v.empty()) {
        try { next = std::stoll(v); } catch (...) {}
    }
    if (next >= 0) next = -1;
    set_meta_("next_placeholder", std::to_string(next - 1));
    return next;
}

void CommunityDb::migrate_to_v14_search_() {
    // Senders by account uid (owner rule: backend identity is the uid, so
    // a rename never drops someone's older messages from a filter, an
    // edit, a delete or a ban purge). Existing rows are matched by the
    // name they were sent under, once; rows nobody holds that name for
    // stay 0 and are only ever matched by name.
    if (!column_exists(db_, "messages", "sender_uid"))
        exec_sql(db_, "ALTER TABLE messages ADD COLUMN sender_uid INTEGER NOT NULL DEFAULT 0;");
    if (get_meta_("sender_uid_v14").empty()) {
        exec_sql(db_,
            "UPDATE messages SET sender_uid = "
            "  COALESCE((SELECT uid FROM members WHERE members.username = messages.sender), 0) "
            "WHERE sender_uid = 0;");
        set_meta_("sender_uid_v14", "1");
    }
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_messages_sender_uid ON messages(sender_uid, id);");
    search_available_ = create_search_index_();
    set_meta_("schema_version", "14");
}

bool CommunityDb::create_search_index_() {
    // Contentless-delete FTS5 (spec 2026-10-14): no second copy of the
    // text, and a delete is a tombstone by rowid rather than a
    // re-tokenisation of the old text (that cost is why the previous
    // triggers were dropped — wipes, prunes and ban purges tokenised every
    // deleted row). Needs SQLite >= 3.43 (built in: cmake/DecibellSQLite.cmake).
    //
    // What the index holds, by version (a different stored version
    // rebuilds it once at startup):
    //   1  the text and file names
    //   2  the same with the Turkish dotless ı stored as i, so ı and i
    //      match each other (unicode61 treats ı as a letter of its own)
    constexpr const char* kIndexVersion = "2";
    static const char* const kTriggers[] = {
        "messages_fts_insert", "messages_fts_delete", "messages_fts_edit", "attachments_fts_bind" };
    auto drop_triggers = [&] {
        for (const char* t : kTriggers)
            exec_sql(db_, (std::string("DROP TRIGGER IF EXISTS ") + t + ";").c_str());
    };
    bool fts5 = false;
    if (sqlite3_libversion_number() >= 3043000) {
        Stmt q(db_, "SELECT fts5_source_id();");
        fts5 = q.s && q.step() == SQLITE_ROW;
    }
    if (!fts5) {
        std::cerr << "[DB] message search disabled: SQLite " << sqlite3_libversion()
                  << " lacks FTS5 or is older than 3.43 (contentless_delete)\n";
        // A DB moved here from a host that had the index: its triggers
        // would make every message write fail on a table this library
        // can't open. Drop them and forget the index, so a later upgrade
        // rebuilds it from scratch rather than trusting a stale one.
        drop_triggers();
        set_meta_("search_index_version", "");
        return false;
    }
    if (get_meta_("search_index_version") == kIndexVersion) {
        Stmt q(db_, "SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages_fts';");
        if (q.s && q.step() == SQLITE_ROW) return true;
        // Version set but the table is gone (dropped by hand): rebuild below.
    }
    // What gets indexed for a message: its text and its unencrypted file
    // names, ı as i.
    const std::string text_of_new = "replace(new.content, 'ı', 'i')";
    auto files_of = [](const char* id) {
        return std::string("replace(COALESCE((SELECT group_concat(filename, ' ') FROM attachments "
                           "WHERE message_id = ") + id + " AND encrypted = 0), ''), 'ı', 'i')";
    };
    // Only plaintext rows of plaintext channels: a sealed row's `content` is
    // a placeholder for old clients and must never match, and an encrypted
    // channel's text isn't searched (owner decision), not even the
    // plaintext left from before its encryption was switched on (when that
    // was still possible).
    const std::string insert_trigger =
        "CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages "
        "WHEN new.envelope IS NULL "
        "  AND NOT EXISTS (SELECT 1 FROM channels WHERE id = new.channel_id AND encrypted = 1) BEGIN "
        "  INSERT INTO messages_fts(rowid, content, files) VALUES (new.id, " + text_of_new + ", ''); "
        "END;";
    // An edit re-indexes the text with the current file names (or drops the
    // row if it became sealed).
    const std::string edit_trigger =
        "CREATE TRIGGER messages_fts_edit AFTER UPDATE OF content, envelope ON messages BEGIN "
        "  DELETE FROM messages_fts WHERE rowid = old.id; "
        "  INSERT INTO messages_fts(rowid, content, files) "
        "    SELECT new.id, " + text_of_new + ", " + files_of("new.id") + " "
        "    WHERE new.envelope IS NULL "
        "      AND NOT EXISTS (SELECT 1 FROM channels WHERE id = new.channel_id AND encrypted = 1); "
        "END;";
    // Attachments bind after their message is inserted (CHANNEL_MSG →
    // bind_attachments): fold the file names in then. Encrypted uploads
    // carry stand-in names and are never indexed.
    const std::string bind_trigger =
        "CREATE TRIGGER attachments_fts_bind AFTER UPDATE OF message_id ON attachments "
        "WHEN old.message_id = 0 AND new.message_id > 0 AND new.encrypted = 0 BEGIN "
        "  INSERT OR REPLACE INTO messages_fts(rowid, content, files) "
        "    SELECT m.id, replace(m.content, 'ı', 'i'), " + files_of("m.id") + " "
        "    FROM messages m WHERE m.id = new.message_id AND m.envelope IS NULL "
        "      AND NOT EXISTS (SELECT 1 FROM channels WHERE id = m.channel_id AND encrypted = 1); "
        "END;";
    const std::string backfill =
        "INSERT INTO messages_fts(rowid, content, files) "
        "  SELECT m.id, replace(m.content, 'ı', 'i'), " + files_of("m.id") + " "
        "  FROM messages m WHERE m.envelope IS NULL "
        "    AND m.channel_id NOT IN (SELECT id FROM channels WHERE encrypted = 1);";

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    drop_triggers();
    bool ok =
        exec_sql(db_, "DROP TABLE IF EXISTS messages_fts;") &&
        exec_sql(db_,
            "CREATE VIRTUAL TABLE messages_fts USING fts5("
            "  content, files, content='', contentless_delete=1,"
            "  tokenize='unicode61 remove_diacritics 2');") &&
        exec_sql(db_, insert_trigger.c_str()) &&
        exec_sql(db_,
            "CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN "
            "  DELETE FROM messages_fts WHERE rowid = old.id; "
            "END;") &&
        exec_sql(db_, edit_trigger.c_str()) &&
        exec_sql(db_, bind_trigger.c_str()) &&
        exec_sql(db_, backfill.c_str());
    if (ok) {
        set_meta_("search_index_version", kIndexVersion);
        exec_sql(db_, "DELETE FROM server_meta WHERE key = 'search_fts_v14';");   // version 1's flag
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (!ok) {
        std::cerr << "[DB] message search disabled: could not create the FTS5 index "
                     "(SQLite built without FTS5?)\n";
        return false;
    }
    std::cout << "[DB] message search index built\n";
    return true;
}

void CommunityDb::migrate_to_v13_topics_invites_() {
    if (!column_exists(db_, "channels", "topic"))
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN topic TEXT NOT NULL DEFAULT '';");
    if (!column_exists(db_, "invites", "for_user"))
        exec_sql(db_, "ALTER TABLE invites ADD COLUMN for_user TEXT NOT NULL DEFAULT '';");
    set_meta_("schema_version", "13");
}

void CommunityDb::migrate_to_v12_category_sync_(int prior_version) {
    if (!column_exists(db_, "channels", "category_sync"))
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN category_sync INTEGER NOT NULL DEFAULT 0;");
    if (get_meta_("category_sync_v12").empty()) {
        // Categories start as plain groups — that's how every server behaved
        // before permissions v3. Only a DB that already ran v11 live had
        // categories whose rows applied to their channels; keep exactly
        // those applying (enforce_sync_invariant_unlocked_ unsyncs the rest,
        // which followed nothing).
        if (prior_version >= 11) {
            exec_sql(db_,
                "UPDATE channels SET category_sync = 1 "
                "WHERE type = 2 AND id IN (SELECT DISTINCT channel_id FROM channel_overwrites);");
        }
        set_meta_("category_sync_v12", "1");
    }
    set_meta_("schema_version", "12");
}

void CommunityDb::migrate_to_v11_permissions_v3_() {
    if (!column_exists(db_, "roles", "manage_each_other"))
        exec_sql(db_, "ALTER TABLE roles ADD COLUMN manage_each_other INTEGER NOT NULL DEFAULT 0;");
    // New channels follow their category; existing rows are fixed up once
    // below (only channels without rows of their own start synced).
    const bool adding_synced = !column_exists(db_, "channels", "perm_synced");
    if (adding_synced)
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN perm_synced INTEGER NOT NULL DEFAULT 1;");
    if (!column_exists(db_, "messages", "suppress_embeds"))
        exec_sql(db_, "ALTER TABLE messages ADD COLUMN suppress_embeds INTEGER NOT NULL DEFAULT 0;");
    if (get_meta_("perm_bits_v11").empty()) {
        if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;   // DB1
        bool ok = true;
        // Everyone keeps doing what they could before: the new ordinary-
        // member bits go to `everyone`...
        {
            Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
            ok = q.s != nullptr;
            if (ok) { q.bind_int64(1, static_cast<int64_t>(perms::kV3Bits)); ok = q.step() == SQLITE_DONE; }
        }
        // ...and whoever held VOICE_MODERATE (now MUTE_MEMBERS, same bit)
        // also gets DEAFEN / MOVE, in roles and in overwrite allow / deny.
        const int64_t old_bit = static_cast<int64_t>(perms::kMuteMembers);
        const int64_t split = static_cast<int64_t>(perms::kDeafenMembers | perms::kMoveMembers);
        for (const char* sql : {
                 "UPDATE roles SET permissions = permissions | ?2 WHERE (permissions & ?1) != 0;",
                 "UPDATE channel_overwrites SET allow = allow | ?2 WHERE (allow & ?1) != 0;",
                 "UPDATE channel_overwrites SET deny = deny | ?2 WHERE (deny & ?1) != 0;" }) {
            if (!ok) break;
            Stmt q(db_, sql);
            ok = q.s != nullptr;
            if (ok) { q.bind_int64(1, old_bit); q.bind_int64(2, split); ok = q.step() == SQLITE_DONE; }
        }
        if (ok && adding_synced) {
            ok = exec_sql(db_,
                "UPDATE channels SET perm_synced = 0 "
                "WHERE id IN (SELECT DISTINCT channel_id FROM channel_overwrites);");
        }
        if (ok) set_meta_("perm_bits_v11", "1");
        exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
        if (!ok) return;
    }
    set_meta_("schema_version", "11");
}

void CommunityDb::migrate_to_v10_upload_activity_() {
    // When a PATCH last landed. 0 = none yet; the sweep then falls back
    // to created_at.
    if (!column_exists(db_, "attachments", "last_activity_at"))
        exec_sql(db_, "ALTER TABLE attachments ADD COLUMN last_activity_at INTEGER NOT NULL DEFAULT 0;");
    set_meta_("schema_version", "10");
}

void CommunityDb::migrate_to_v9_e2ee_() {
    if (!column_exists(db_, "channels", "encrypted"))
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN encrypted INTEGER NOT NULL DEFAULT 0;");
    // The sealed body of a message in an encrypted channel; NULL = plaintext.
    if (!column_exists(db_, "messages", "envelope"))
        exec_sql(db_, "ALTER TABLE messages ADD COLUMN envelope BLOB;");
    // Key escrow: epochs per channel and one opaque blob per (epoch,
    // recipient), sealed by a member to a member. The server never holds
    // a key.
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS channel_key_epochs ("
        "  channel_id TEXT NOT NULL,"
        "  epoch INTEGER NOT NULL,"
        "  created_by TEXT NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  PRIMARY KEY (channel_id, epoch)"
        ");");
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS channel_key_blobs ("
        "  channel_id TEXT NOT NULL,"
        "  epoch INTEGER NOT NULL,"
        "  recipient TEXT NOT NULL,"
        "  sender TEXT NOT NULL,"
        "  blob BLOB NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  PRIMARY KEY (channel_id, epoch, recipient)"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_channel_key_blobs_recipient "
        "ON channel_key_blobs(recipient, channel_id);");
    // Encrypted-channel uploads: ciphertext blobs whose real metadata
    // lives in the message envelope.
    if (!column_exists(db_, "attachments", "encrypted"))
        exec_sql(db_, "ALTER TABLE attachments ADD COLUMN encrypted INTEGER NOT NULL DEFAULT 0;");
    set_meta_("schema_version", "9");
}

void CommunityDb::migrate_to_v8_uid_() {
    // From v15 on, uid is the primary key of both tables.
    if (column_exists(db_, "member_roles", "uid")) return;
    if (!column_exists(db_, "members", "uid"))
        exec_sql(db_, "ALTER TABLE members ADD COLUMN uid INTEGER NOT NULL DEFAULT 0;");
    if (!column_exists(db_, "bans", "uid"))
        exec_sql(db_, "ALTER TABLE bans ADD COLUMN uid INTEGER NOT NULL DEFAULT 0;");
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_bans_uid ON bans(uid) WHERE uid > 0;");
    // Identity is one row per central uid. The partial unique index enforces
    // that going forward (many pre-Theme-A rows legitimately share uid=0, so
    // it is scoped to uid<>0). Creation fails only if a legacy DB already
    // holds a duplicate nonzero uid from before the C2 fix — log and carry
    // on; get_member_by_uid still resolves deterministically via LIMIT 1.
    if (!exec_sql(db_, "CREATE UNIQUE INDEX IF NOT EXISTS idx_members_uid ON members(uid) WHERE uid <> 0;")) {
        std::cerr << "[DB] idx_members_uid not created (pre-existing duplicate uid?); "
                     "uid resolution falls back to LIMIT 1\n";
    }
    set_meta_("schema_version", "8");
}

void CommunityDb::migrate_to_v7_moderation_() {
    struct Col { const char* table; const char* name; const char* ddl; } cols[] = {
        { "members",  "timed_out_until",  "timed_out_until INTEGER NOT NULL DEFAULT 0" },
        { "members",  "server_muted",     "server_muted INTEGER NOT NULL DEFAULT 0" },
        { "members",  "server_deafened",  "server_deafened INTEGER NOT NULL DEFAULT 0" },
        { "bans",     "expires_at",       "expires_at INTEGER NOT NULL DEFAULT 0" },
        { "channels", "slowmode_seconds", "slowmode_seconds INTEGER NOT NULL DEFAULT 0" },
    };
    for (const auto& c : cols) {
        if (!column_exists(db_, c.table, c.name)) {
            std::string sql = std::string("ALTER TABLE ") + c.table + " ADD COLUMN " + c.ddl + ";";
            exec_sql(db_, sql.c_str());
        }
    }
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS audit_log ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  ts INTEGER NOT NULL,"
        "  actor TEXT NOT NULL,"
        "  action TEXT NOT NULL,"
        "  target TEXT NOT NULL DEFAULT '',"
        "  channel_id TEXT NOT NULL DEFAULT '',"
        "  details TEXT NOT NULL DEFAULT ''"
        ");");
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_log(ts);");
    set_meta_("schema_version", "7");
}

void CommunityDb::migrate_to_v6_overwrites_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS channel_overwrites ("
        "  channel_id TEXT NOT NULL,"
        "  target_type INTEGER NOT NULL,"
        "  target_id TEXT NOT NULL,"
        "  allow INTEGER NOT NULL DEFAULT 0,"
        "  deny INTEGER NOT NULL DEFAULT 0,"
        "  PRIMARY KEY (channel_id, target_type, target_id)"
        ");");
    // Grant the v2 bits (VIEW_CHANNEL / READ_HISTORY / ATTACH_FILES) to an
    // existing `everyone` exactly once, so an upgraded server keeps
    // behaving as it did until an operator tightens something. (A fresh
    // server seeds them via kDefaultEveryone.)
    if (get_meta_("perm_bits_v6").empty()) {
        Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
        if (q.s) {
            q.bind_int64(1, static_cast<int64_t>(perms::kV2Bits));
            q.step();
        }
        set_meta_("perm_bits_v6", "1");
    }
    set_meta_("schema_version", "6");
}

void CommunityDb::migrate_to_v5_roles_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS roles ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  name TEXT NOT NULL,"
        "  color INTEGER NOT NULL DEFAULT 0,"
        "  position INTEGER NOT NULL DEFAULT 0,"
        "  permissions INTEGER NOT NULL DEFAULT 0,"
        "  is_default INTEGER NOT NULL DEFAULT 0"
        ");");
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS member_roles ("
        "  username TEXT NOT NULL,"
        "  role_id INTEGER NOT NULL,"
        "  PRIMARY KEY (username, role_id)"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_member_roles_role "
        "ON member_roles(role_id);");

    // Seed the default `everyone` role exactly once. Position 0 is
    // reserved for it; it's implicit on every member and undeletable.
    {
        Stmt check(db_, "SELECT COUNT(*) FROM roles WHERE is_default=1;");
        if (check.s && check.step() == SQLITE_ROW && check.col_int(0) == 0) {
            Stmt ins(db_,
                "INSERT INTO roles(name, color, position, permissions, is_default) "
                "VALUES('everyone', 0, 0, ?, 1);");
            if (ins.s) {
                ins.bind_int64(1, static_cast<int64_t>(perms::kDefaultEveryone));
                ins.step();
            }
        }
    }
    set_meta_("schema_version", "5");
}

namespace {
// Returns true if the table has a column with the given name. Used to make
// column-add migrations idempotent without a full ALTER-TABLE error dance.
bool column_exists(sqlite3* db, const char* table, const char* column) {
    std::string sql = std::string("PRAGMA table_info(") + table + ");";
    Stmt q(db, sql.c_str());
    if (!q.s) return false;
    while (q.step() == SQLITE_ROW) {
        // PRAGMA table_info columns: cid(0) name(1) type(2) notnull(3) dflt(4) pk(5)
        if (q.col_text(1) == column) return true;
    }
    return false;
}
} // namespace

void CommunityDb::migrate_to_v2_() {
    // Per-channel retention columns on `channels`. 0 = keep forever.
    // Text retention governs the message row itself; attachment retentions
    // soft-delete the blob while leaving a metadata tombstone.
    struct ChannelCol { const char* name; } cols[] = {
        { "retention_days_text"     },
        { "retention_days_image"    },
        { "retention_days_video"    },
        { "retention_days_document" },
        { "retention_days_audio"    },
    };
    for (const auto& c : cols) {
        if (!column_exists(db_, "channels", c.name)) {
            std::string sql = std::string("ALTER TABLE channels ADD COLUMN ")
                              + c.name + " INTEGER NOT NULL DEFAULT 0;";
            exec_sql(db_, sql.c_str());
        }
    }

    // Persistent messages.
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS messages ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  channel_id TEXT NOT NULL,"
        "  sender TEXT NOT NULL,"
        "  content TEXT NOT NULL,"
        "  timestamp INTEGER NOT NULL,"
        "  edited_at INTEGER NOT NULL DEFAULT 0,"
        "  reply_to INTEGER NOT NULL DEFAULT 0"
        ");");
    // edited_at / reply_to added later — backfill on existing message tables.
    if (!column_exists(db_, "messages", "edited_at"))
        exec_sql(db_, "ALTER TABLE messages ADD COLUMN edited_at INTEGER NOT NULL DEFAULT 0;");
    if (!column_exists(db_, "messages", "reply_to"))
        exec_sql(db_, "ALTER TABLE messages ADD COLUMN reply_to INTEGER NOT NULL DEFAULT 0;");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_messages_channel_id "
        "ON messages(channel_id, id DESC);");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_messages_channel_ts "
        "ON messages(channel_id, timestamp);");

    // Attachments — tombstone on purge (storage_path = NULL, purged_at != 0)
    // rather than DELETE so the UI can render "file X cleaned up after N days".
    //
    // message_id=0 means "pending" — the attachment is mid-upload or the
    // uploader hasn't yet referenced it in a CHANNEL_MSG. Abandoned pending
    // rows older than 1 hour are swept by the retention loop.
    //
    // upload_status:
    //   'uploading' — bytes still arriving; do NOT serve or bind
    //   'ready'     — file is final on disk at storage_path
    // Defaults to 'ready' for backwards compatibility on fresh v3 installs
    // (so any manually-inserted rows don't get treated as pending).
    // No FK on message_id: pending uploads carry message_id=0 as a "not yet
    // bound" sentinel, which would violate any FK to messages(id). We handle
    // orphan cleanup ourselves in prune_text_messages and the
    // pending-uploads sweep, so the FK isn't pulling weight here anyway.
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS attachments ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  message_id INTEGER NOT NULL DEFAULT 0,"
        "  kind INTEGER NOT NULL,"
        "  filename TEXT NOT NULL,"
        "  mime TEXT NOT NULL DEFAULT '',"
        "  size_bytes INTEGER NOT NULL DEFAULT 0,"
        "  storage_path TEXT,"
        "  position INTEGER NOT NULL DEFAULT 0,"
        "  created_at INTEGER NOT NULL,"
        "  purged_at INTEGER NOT NULL DEFAULT 0,"
        "  upload_status TEXT NOT NULL DEFAULT 'ready',"
        "  expected_size INTEGER NOT NULL DEFAULT 0,"
        "  uploader TEXT NOT NULL DEFAULT '',"
        "  channel_id TEXT NOT NULL DEFAULT '',"
        "  width INTEGER NOT NULL DEFAULT 0,"
        "  height INTEGER NOT NULL DEFAULT 0,"
        "  thumbnail_size_bytes INTEGER NOT NULL DEFAULT 0,"
        "  thumbnail_sizes_mask INTEGER NOT NULL DEFAULT 0,"
        "  duration_ms INTEGER NOT NULL DEFAULT 0"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_attachments_message "
        "ON attachments(message_id);");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_attachments_kind_created "
        "ON attachments(kind, created_at) WHERE purged_at = 0;");
    // Additive migration for pre-v3 DBs that have the attachments table but
    // not the upload-lifecycle columns. CREATE TABLE above is a no-op if the
    // table exists, so we ALTER each new column in idempotently.
    struct AttachCol { const char* name; const char* ddl; };
    const AttachCol attach_cols[] = {
        { "upload_status", "upload_status TEXT NOT NULL DEFAULT 'ready'" },
        { "expected_size", "expected_size INTEGER NOT NULL DEFAULT 0" },
        { "uploader",      "uploader TEXT NOT NULL DEFAULT ''" },
        { "channel_id",    "channel_id TEXT NOT NULL DEFAULT ''" },
        { "width",         "width INTEGER NOT NULL DEFAULT 0" },
        { "height",        "height INTEGER NOT NULL DEFAULT 0" },
        { "thumbnail_size_bytes",
                           "thumbnail_size_bytes INTEGER NOT NULL DEFAULT 0" },
        { "thumbnail_sizes_mask",
                           "thumbnail_sizes_mask INTEGER NOT NULL DEFAULT 0" },
        { "duration_ms",   "duration_ms INTEGER NOT NULL DEFAULT 0" },
        { "placeholder",   "placeholder TEXT NOT NULL DEFAULT ''" },
    };
    for (const auto& c : attach_cols) {
        if (!column_exists(db_, "attachments", c.name)) {
            std::string sql = std::string("ALTER TABLE attachments ADD COLUMN ") + c.ddl + ";";
            exec_sql(db_, sql.c_str());
        }
    }
    // Backfill: rows that were uploaded under the legacy single-size
    // thumbnail scheme have their bytes counted but no bit set in the
    // new mask. Mark them as having the 320 px size (bit 0) so the
    // size-aware GET handler can route to the legacy ".thumb.jpg"
    // file. Idempotent — re-running just touches the same rows.
    exec_sql(db_,
        "UPDATE attachments SET thumbnail_sizes_mask = 1 "
        "WHERE thumbnail_size_bytes > 0 AND thumbnail_sizes_mask = 0;");
    // For sweeping abandoned pending uploads cheaply.
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_attachments_pending "
        "ON attachments(created_at) WHERE message_id = 0;");
    // wipe_channel / delete_channel filter attachments by channel_id
    // (full scans without this). Rows from before channel_id existed
    // have '' and were orphaned by wipe/delete — backfill from the
    // bound message once; idempotent.
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_attachments_channel "
        "ON attachments(channel_id);");
    exec_sql(db_,
        "UPDATE attachments SET channel_id = "
        "  (SELECT channel_id FROM messages WHERE messages.id = attachments.message_id) "
        "WHERE channel_id = '' AND message_id > 0 "
        "  AND EXISTS (SELECT 1 FROM messages WHERE messages.id = attachments.message_id);");

    // Message search (FTS5) is NOT maintained yet (P6): the previous
    // schema mirrored every message into a content-less FTS5 table via
    // AFTER INSERT/DELETE/UPDATE triggers, which doubled every write and
    // made wipes / prunes / ban purges tokenise and delete row by row —
    // for a search UI that doesn't exist. Drop the triggers and the table
    // once; when search ships, recreate them and backfill with
    //   INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
    if (get_meta_("fts_dropped_v8").empty()) {
        exec_sql(db_, "DROP TRIGGER IF EXISTS messages_ai;");
        exec_sql(db_, "DROP TRIGGER IF EXISTS messages_ad;");
        exec_sql(db_, "DROP TRIGGER IF EXISTS messages_au;");
        exec_sql(db_, "DROP TABLE IF EXISTS messages_fts;");
        set_meta_("fts_dropped_v8", "1");
    }

    set_meta_("schema_version", "3");

    // --- v4: drop FK + NOT NULL on attachments.message_id ---
    //
    // Earlier schemas declared `message_id INTEGER NOT NULL` plus a
    // `FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE`.
    // The pending-upload flow uses message_id=0 as "not yet bound to a
    // message", which violates that FK and rejected every /attachments/init
    // with a 500. Recreate the table without the FK; orphan cleanup is now
    // explicit in prune_text_messages and the pending-uploads sweep.
    //
    // Detect via the literal CREATE TABLE text in sqlite_master rather than
    // PRAGMA foreign_key_list — the PRAGMA returns no rows in some sqlite
    // builds depending on PRAGMA foreign_keys state, which silently
    // skipped this migration in the field.
    {
        std::string create_sql;
        {
            Stmt q(db_,
                "SELECT sql FROM sqlite_master "
                "WHERE type='table' AND name='attachments';");
            if (q.s && q.step() == SQLITE_ROW) {
                create_sql = q.col_text(0);
            }
        }
        const bool has_fk =
            create_sql.find("FOREIGN KEY") != std::string::npos ||
            create_sql.find("foreign key") != std::string::npos ||
            create_sql.find("REFERENCES")  != std::string::npos;

        if (has_fk) {
            std::cerr << "[DB] migrating attachments table to v4 "
                         "(dropping FK on message_id)\n";

            // SQLite forbids changing PRAGMA foreign_keys mid-transaction —
            // toggle it before BEGIN, restore after COMMIT. Bail out
            // immediately on any failure so we don't leave the table in
            // half-renamed state.
            auto must = [&](const char* sql) -> bool {
                if (!exec_sql(db_, sql)) {
                    std::cerr << "[DB] v4 migration aborted at: " << sql << "\n";
                    return false;
                }
                return true;
            };

            if (!must("PRAGMA foreign_keys=OFF;")) return;
            // Wipe any leftover from a prior aborted migration attempt so
            // the CREATE below doesn't fail with "table already exists".
            // Safe in the no-leftover case — DROP IF EXISTS is a no-op.
            must("DROP TABLE IF EXISTS attachments_v4;");
            if (!must("BEGIN;")) return;
            // The v4 rebuild preserves every post-v2 column we've added
            // since — including width/height, back-filled by the ALTER
            // loop above. That way the rebuild's INSERT doesn't silently
            // drop fresh columns and we don't have to chase schema drift
            // across two launches.
            bool ok =
                must("CREATE TABLE attachments_v4 ("
                     "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
                     "  message_id INTEGER NOT NULL DEFAULT 0,"
                     "  kind INTEGER NOT NULL,"
                     "  filename TEXT NOT NULL,"
                     "  mime TEXT NOT NULL DEFAULT '',"
                     "  size_bytes INTEGER NOT NULL DEFAULT 0,"
                     "  storage_path TEXT,"
                     "  position INTEGER NOT NULL DEFAULT 0,"
                     "  created_at INTEGER NOT NULL,"
                     "  purged_at INTEGER NOT NULL DEFAULT 0,"
                     "  upload_status TEXT NOT NULL DEFAULT 'ready',"
                     "  expected_size INTEGER NOT NULL DEFAULT 0,"
                     "  uploader TEXT NOT NULL DEFAULT '',"
                     "  channel_id TEXT NOT NULL DEFAULT '',"
                     "  width INTEGER NOT NULL DEFAULT 0,"
                     "  height INTEGER NOT NULL DEFAULT 0,"
                     "  thumbnail_size_bytes INTEGER NOT NULL DEFAULT 0,"
                     "  thumbnail_sizes_mask INTEGER NOT NULL DEFAULT 0,"
                     "  duration_ms INTEGER NOT NULL DEFAULT 0,"
                     "  placeholder TEXT NOT NULL DEFAULT ''"
                     ");") &&
                must("INSERT INTO attachments_v4 "
                     "  (id, message_id, kind, filename, mime, size_bytes, "
                     "   storage_path, position, created_at, purged_at, "
                     "   upload_status, expected_size, uploader, channel_id, "
                     "   width, height, thumbnail_size_bytes, thumbnail_sizes_mask, "
                     "   duration_ms, placeholder) "
                     "SELECT id, message_id, kind, filename, mime, size_bytes, "
                     "       storage_path, position, created_at, purged_at, "
                     "       upload_status, expected_size, uploader, channel_id, "
                     "       width, height, thumbnail_size_bytes, thumbnail_sizes_mask, "
                     "       duration_ms, placeholder "
                     "FROM attachments;") &&
                must("DROP TABLE attachments;") &&
                must("ALTER TABLE attachments_v4 RENAME TO attachments;");

            if (!ok) {
                exec_sql(db_, "ROLLBACK;");
                exec_sql(db_, "PRAGMA foreign_keys=ON;");
                return;
            }
            if (!must("COMMIT;")) {
                exec_sql(db_, "ROLLBACK;");
                exec_sql(db_, "PRAGMA foreign_keys=ON;");
                return;
            }
            must("PRAGMA foreign_keys=ON;");

            // DROP TABLE drops indices too — recreate.
            exec_sql(db_,
                "CREATE INDEX IF NOT EXISTS idx_attachments_message "
                "ON attachments(message_id);");
            exec_sql(db_,
                "CREATE INDEX IF NOT EXISTS idx_attachments_kind_created "
                "ON attachments(kind, created_at) WHERE purged_at = 0;");
            exec_sql(db_,
                "CREATE INDEX IF NOT EXISTS idx_attachments_pending "
                "ON attachments(created_at) WHERE message_id = 0;");

            std::cerr << "[DB] attachments table migrated to v4 (no FK)\n";
        }
    }
    set_meta_("schema_version", "4");
}

void CommunityDb::seed_if_empty_(const std::string& owner,
                                 const std::string& name,
                                 const std::string& desc) {
    // Freshness is judged by the absence of the `owner_uid` meta key — NOT
    // by COUNT(*) on server_meta. init_schema_ runs before seeding and its
    // migrations already stamp schema_version into server_meta, so a
    // count-based check sees a "non-empty" table on a brand-new file and
    // skips seeding entirely: the DB comes up ownerless, every owner-gated
    // feature is dead, and the owner can't even join (membership requires
    // an invite only the owner could create). This also repairs DBs
    // created while that bug was live, the first time they boot with
    // DECIBELL_OWNER_USERNAME set.
    if (!get_meta_("owner_uid").empty()) {
        // Existing DB: the DB is the source of truth for name/description
        // (they're editable in-app via SERVER_UPDATE_REQ); env vars only
        // fill a still-empty name. Owner is never overwritten here —
        // ownership transfers go through TRANSFER_OWNERSHIP_REQ.
        if (get_meta_("server_name").empty() && !name.empty()) set_meta_("server_name", name);
        return;
    }
    if (owner.empty()) {
        // Nothing to seed with (main() normally refuses to start a fresh
        // DB without an owner; this guards the repair path).
        return;
    }

    // The operator names the owner, so their uid isn't known until their
    // token first authenticates: the owner (and their member row) start
    // under a placeholder that claim_legacy rewrites then.
    const int64_t placeholder = next_placeholder_unlocked_();
    {
        Stmt q(db_, "INSERT OR REPLACE INTO legacy_claims(username, uid) VALUES(?, ?);");
        if (q.s) { q.bind_text(1, owner); q.bind_int64(2, placeholder); q.step(); }
    }
    // The configured name claims ownership for 14 days: the operator names
    // themselves, and nobody else can hold that name sooner.
    set_meta_("legacy_claims_until", std::to_string(now_seconds() + kNameReservation));
    // schema_version is stamped by the migrations in init_schema_ —
    // don't overwrite it here.
    set_meta_("owner_uid", std::to_string(placeholder));
    set_meta_("server_name", name);
    set_meta_("server_description", desc);

    // Owner is automatically a member.
    {
        Stmt ins(db_,
            "INSERT OR IGNORE INTO members(uid, username, joined_at, nickname) "
            "VALUES(?, ?, ?, '');");
        if (ins.s) {
            ins.bind_int64(1, placeholder);
            ins.bind_text(2, owner);
            ins.bind_int64(3, now_seconds());
            ins.step();
        }
    }

    ensure_default_channels_();

    std::cout << "[DB] Seeded community DB. Owner: " << owner << "\n";
}

void CommunityDb::ensure_default_channels_() {
    // Canonical default channel set, applied exactly once per seed
    // version and recorded in server_meta. Deleted defaults must stay
    // deleted across restarts — a CHANNEL_DELETE_REQ is an operator
    // decision, not a drift to heal — so this is NOT an every-boot
    // INSERT OR IGNORE:
    //   - fresh DB (no channels yet): insert the whole set, stamp.
    //   - DB that pre-dates the stamp (upgraded server): the operator's
    //     channel list is authoritative; stamp without inserting.
    //   - future seed additions: bump kSeedChannelsVersion and insert
    //     only the NEW ids in a targeted branch below.
    constexpr const char* kSeedChannelsVersion = "1";
    if (get_meta_("seed_channels_version") == kSeedChannelsVersion) return;

    bool has_channels = false;
    {
        Stmt q(db_, "SELECT 1 FROM channels LIMIT 1;");
        if (q.s && q.step() == SQLITE_ROW) has_channels = true;
    }
    if (has_channels) {
        set_meta_("seed_channels_version", kSeedChannelsVersion);
        return;
    }

    struct Seed {
        const char* id;
        const char* name;
        int type;     // 0 text, 1 voice
        int position;
        int bitrate;
    };
    const Seed seeds[] = {
        { "general",       "general",       0, 0, 0  },
        { "announcements", "announcements", 0, 1, 0  },
        { "voice-lounge",  "Voice Lounge",  1, 2, 64 },
        { "voice-lounge-2","Voice Lounge 2",1, 3, 64 },
    };
    for (const auto& seed : seeds) {
        Stmt ins(db_,
            "INSERT OR IGNORE INTO channels(id, name, type, position, voice_bitrate_kbps) "
            "VALUES(?, ?, ?, ?, ?);");
        if (!ins.s) continue;
        ins.bind_text(1, seed.id);
        ins.bind_text(2, seed.name);
        ins.bind_int(3, seed.type);
        ins.bind_int(4, seed.position);
        ins.bind_int(5, seed.bitrate);
        ins.step();
    }
    set_meta_("seed_channels_version", kSeedChannelsVersion);
}

std::string CommunityDb::get_meta_(const std::string& key) const {
    Stmt q(db_, "SELECT value FROM server_meta WHERE key=?;");
    if (!q.s) return {};
    q.bind_text(1, key);
    if (q.step() == SQLITE_ROW) return q.col_text(0);
    return {};
}

void CommunityDb::set_meta_(const std::string& key, const std::string& value) {
    Stmt q(db_,
        "INSERT INTO server_meta(key, value) VALUES(?, ?) "
        "ON CONFLICT(key) DO UPDATE SET value=excluded.value;");
    if (!q.s) return;
    q.bind_text(1, key);
    q.bind_text(2, value);
    q.step();
    if (key == "owner_uid") {
        try { owner_cache_ = std::stoll(value); } catch (...) { owner_cache_ = 0; }
        invalidate_perm_cache_();
    }
}

int64_t CommunityDb::owner_uid() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return owner_cache_;
}

void CommunityDb::invalidate_perm_cache_() {
    perm_cache_.clear();
    channel_perm_cache_.clear();
}

void CommunityDb::invalidate_user_perms_(int64_t uid) {
    perm_cache_.erase(uid);
    channel_perm_cache_.erase(uid);
}

int64_t CommunityDb::central_server_id() const {
    std::lock_guard<std::mutex> lock(mutex_);
    auto s = get_meta_("central_server_id");
    if (s.empty()) return 0;
    try {
        return std::stoll(s);
    } catch (...) {
        return 0;
    }
}

void CommunityDb::set_central_server_id(int64_t id) {
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("central_server_id", std::to_string(id));
}

std::string CommunityDb::central_cert_fingerprint() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return get_meta_("central_cert_fingerprint");
}

void CommunityDb::set_central_cert_fingerprint(const std::string& fp) {
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("central_cert_fingerprint", fp);
}

std::string CommunityDb::server_name() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return get_meta_("server_name");
}

std::string CommunityDb::server_description() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return get_meta_("server_description");
}

void CommunityDb::set_server_meta(const std::string& name, const std::string& description) {
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("server_name", name);
    set_meta_("server_description", description);
}

bool CommunityDb::public_listing() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return get_meta_("public_listing") == "1";
}

void CommunityDb::set_public_listing(bool on) {
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("public_listing", on ? "1" : "0");
}

bool CommunityDb::transfer_ownership(int64_t new_owner_uid) {
    std::lock_guard<std::mutex> lock(mutex_);
    {
        Stmt q(db_, "SELECT 1 FROM members WHERE uid=?;");
        if (!q.s) return false;
        q.bind_int64(1, new_owner_uid);
        if (q.step() != SQLITE_ROW) return false;
    }
    set_meta_("owner_uid", std::to_string(new_owner_uid));   // refreshes owner_cache_ + invalidates perms
    return true;
}

bool CommunityDb::is_member(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT 1 FROM members WHERE uid=?;");
    if (!q.s) return false;
    q.bind_int64(1, uid);
    return q.step() == SQLITE_ROW;
}

bool CommunityDb::add_member(int64_t uid, const std::string& username, int64_t name_iat) {
    if (uid <= 0) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    // A newcomer starts clean: the row is keyed by their uid, so nothing
    // stored for another account (even under the same name) applies.
    invalidate_user_perms_(uid);
    Stmt q(db_,
        "INSERT INTO members(uid, username, joined_at, nickname, name_iat) VALUES(?, ?, ?, '', ?);");
    if (!q.s) return false;
    q.bind_int64(1, uid);
    q.bind_text(2, username);
    q.bind_int64(3, now_seconds());
    q.bind_int64(4, name_iat);
    const bool inserted = (q.step() == SQLITE_DONE && sqlite3_changes(db_) > 0);
    if (inserted) {
        // Seed initial read cursors to each existing channel's latest message so
        // joining an established server doesn't light up old history as unread.
        Stmt seed(db_,
            "INSERT OR IGNORE INTO channel_read_cursors(uid, channel_id, last_read_id, manual_unread) "
            "SELECT ?, c.id, COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = c.id), 0), 0 "
            "FROM channels c WHERE c.type = 0;");
        if (seed.s) {
            seed.bind_int64(1, uid);
            seed.step();
        }
    }
    return inserted;
}

void CommunityDb::ensure_legacy_claims_deadline_() {
    if (!get_meta_("legacy_claims_until").empty()) return;
    Stmt q(db_, "SELECT COUNT(*) FROM legacy_claims;");
    if (!q.s || q.step() != SQLITE_ROW || q.col_int64(0) == 0) return;
    const int64_t until = std::min(now_seconds(), kRenamesShippedAt) + kNameReservation;
    set_meta_("legacy_claims_until", std::to_string(until));
}

bool CommunityDb::claim_legacy(int64_t uid, const std::string& username, int64_t* claimed) {
    if (uid <= 0 || username.empty()) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    // Past the deadline a name may belong to someone else: what's left
    // unclaimed stays with its placeholder (moderators can still remove it).
    {
        int64_t until = 0;
        try { until = std::stoll(get_meta_("legacy_claims_until")); } catch (...) {}
        if (until > 0 && now_seconds() >= until) {
            exec_sql(db_, "DELETE FROM legacy_claims;");
            return false;
        }
    }
    int64_t placeholder = 0;
    {
        Stmt q(db_, "SELECT uid FROM legacy_claims WHERE username=?;");
        if (!q.s) return false;
        q.bind_text(1, username);
        if (q.step() != SQLITE_ROW) return false;
        placeholder = q.col_int64(0);
    }
    if (placeholder >= 0) return false;
    // Only for an account that isn't a member under its uid yet: a member
    // renamed onto this name must not absorb what the name's previous
    // holder left here.
    {
        Stmt q(db_, "SELECT 1 FROM members WHERE uid=?;");
        if (!q.s) return false;
        q.bind_int64(1, uid);
        if (q.step() == SQLITE_ROW) return false;
    }
    invalidate_perm_cache_();
    overwrites_cache_.clear();
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    // Every column that can hold a uid. Tables keyed by it rewrite with OR
    // IGNORE and drop what collided (the real uid's row wins).
    static const char* const kRewrites[] = {
        "UPDATE OR IGNORE members SET uid=?1 WHERE uid=?2;",
        "DELETE FROM members WHERE uid=?2;",
        "UPDATE OR IGNORE member_roles SET uid=?1 WHERE uid=?2;",
        "DELETE FROM member_roles WHERE uid=?2;",
        "UPDATE OR IGNORE channel_overwrites SET target_id=CAST(?1 AS TEXT) "
        "  WHERE target_type=1 AND target_id=CAST(?2 AS TEXT);",
        "DELETE FROM channel_overwrites WHERE target_type=1 AND target_id=CAST(?2 AS TEXT);",
        "UPDATE OR IGNORE bans SET uid=?1 WHERE uid=?2;",
        "DELETE FROM bans WHERE uid=?2;",
        "UPDATE bans SET banned_by_uid=?1 WHERE banned_by_uid=?2;",
        "UPDATE invites SET created_by_uid=?1 WHERE created_by_uid=?2;",
        "UPDATE invites SET for_uid=?1 WHERE for_uid=?2;",
        "UPDATE attachments SET uploader_uid=?1 WHERE uploader_uid=?2;",
        "UPDATE channel_key_epochs SET created_by_uid=?1 WHERE created_by_uid=?2;",
        "UPDATE OR IGNORE channel_key_blobs SET recipient_uid=?1 WHERE recipient_uid=?2;",
        "DELETE FROM channel_key_blobs WHERE recipient_uid=?2;",
        "UPDATE channel_key_blobs SET sender_uid=?1 WHERE sender_uid=?2;",
        "UPDATE OR IGNORE channel_key_refusals SET recipient_uid=?1 WHERE recipient_uid=?2;",
        "DELETE FROM channel_key_refusals WHERE recipient_uid=?2;",
        "UPDATE OR IGNORE channel_key_refusals SET sender_uid=?1 WHERE sender_uid=?2;",
        "DELETE FROM channel_key_refusals WHERE sender_uid=?2;",
        "UPDATE messages SET sender_uid=?1 WHERE sender_uid=?2;",
        "UPDATE audit_log SET actor_uid=?1 WHERE actor_uid=?2;",
        "UPDATE audit_log SET target_uid=?1 WHERE target_uid=?2;",
        "DELETE FROM legacy_claims WHERE uid=?2;",
    };
    bool ok = true;
    for (const char* sql : kRewrites) {
        Stmt q(db_, sql);
        ok = q.s != nullptr;
        if (!ok) break;
        q.bind_int64(1, uid);
        q.bind_int64(2, placeholder);
        ok = q.step() == SQLITE_DONE;
        if (!ok) break;
    }
    if (ok && owner_cache_ == placeholder) set_meta_("owner_uid", std::to_string(uid));
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (ok) {
        // A placeholder never had a session, so no voice pass to move; the
        // owner cache was refreshed by set_meta_ inside the transaction.
        std::cout << "[DB] " << username << " claimed legacy uid " << placeholder
                  << " as " << uid << "\n";
        if (claimed) *claimed = placeholder;
    } else {
        try { owner_cache_ = std::stoll(get_meta_("owner_uid")); } catch (...) {}
        invalidate_perm_cache_();
    }
    return ok;
}

std::optional<std::string> CommunityDb::refresh_member_name(int64_t uid, const std::string& username,
                                                            int64_t iat, std::string* current) {
    if (current) current->clear();   // stays empty unless the member row exists
    if (uid <= 0 || username.empty()) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);
    std::string old;
    int64_t named_at = 0;
    {
        Stmt q(db_, "SELECT username, name_iat FROM members WHERE uid=?;");
        if (!q.s) return std::nullopt;
        q.bind_int64(1, uid);
        if (q.step() != SQLITE_ROW) return std::nullopt;
        old = q.col_text(0);
        named_at = q.col_int64(1);
    }
    if (iat < named_at) {
        // An older token than the one that named them: keep the newer name.
        if (current) *current = old;
        return std::nullopt;
    }
    Stmt q(db_, "UPDATE members SET username=?, name_iat=? WHERE uid=?;");
    if (!q.s) return std::nullopt;
    q.bind_text(1, username);
    q.bind_int64(2, iat);
    q.bind_int64(3, uid);
    if (q.step() != SQLITE_DONE) {
        if (current) *current = old;
        return std::nullopt;
    }
    if (current) *current = username;
    if (old == username) return std::nullopt;
    return old;
}

bool CommunityDb::remove_member(int64_t uid) {
    std::lock_guard<std::mutex> lock(mutex_);
    invalidate_user_perms_(uid);
    overwrites_cache_.clear();
    voice_passes_.erase(uid);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    {
        Stmt q(db_, "DELETE FROM channel_overwrites WHERE target_type=1 AND target_id=?;");
        if (q.s) { q.bind_text(1, std::to_string(uid)); q.step(); }
    }
    // Role assignments don't survive leaving/kick — a rejoining member
    // starts clean, matching Discord semantics.
    {
        Stmt q(db_, "DELETE FROM member_roles WHERE uid=?;");
        if (q.s) { q.bind_int64(1, uid); q.step(); }
    }
    {
        Stmt q(db_, "DELETE FROM channel_read_cursors WHERE uid=?;");
        if (q.s) { q.bind_int64(1, uid); q.step(); }
    }
    bool was_member = false;
    {
        Stmt q(db_, "DELETE FROM members WHERE uid=?;");
        if (!q.s) { exec_sql(db_, "ROLLBACK;"); return false; }
        q.bind_int64(1, uid);
        if (q.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); return false; }
        was_member = sqlite3_changes(db_) > 0;
    }
    exec_sql(db_, "COMMIT;");
    return was_member;
}

namespace {
constexpr const char* kMemberCols =
    "uid, username, joined_at, nickname, timed_out_until, server_muted, server_deafened";
DbMember member_from_row(const Stmt& q) {
    DbMember m;
    m.uid = q.col_int64(0);
    m.username = q.col_text(1);
    m.joined_at = q.col_int64(2);
    m.nickname = q.col_text(3);
    m.timed_out_until = q.col_int64(4);
    m.server_muted = q.col_int(5) != 0;
    m.server_deafened = q.col_int(6) != 0;
    return m;
}
} // namespace

std::vector<DbMember> CommunityDb::list_members() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbMember> out;
    const std::string sql = std::string("SELECT ") + kMemberCols + " FROM members ORDER BY joined_at ASC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out.push_back(member_from_row(q));
    return out;
}

int64_t CommunityDb::data_version() const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "PRAGMA data_version;");
    if (!q.s || q.step() != SQLITE_ROW) return -1;
    return q.col_int64(0);
}

std::optional<DbMember> CommunityDb::get_member(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string sql = std::string("SELECT ") + kMemberCols + " FROM members WHERE uid=?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_int64(1, uid);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return member_from_row(q);
}

bool CommunityDb::set_timeout(int64_t uid, int64_t until) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE members SET timed_out_until=? WHERE uid=?;");
    if (!q.s) return false;
    q.bind_int64(1, until < 0 ? 0 : until);
    q.bind_int64(2, uid);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::set_server_voice_flags(int64_t uid, bool muted, bool deafened) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE members SET server_muted=?, server_deafened=? WHERE uid=?;");
    if (!q.s) return false;
    q.bind_int(1, muted ? 1 : 0);
    q.bind_int(2, deafened ? 1 : 0);
    q.bind_int64(3, uid);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

int64_t CommunityDb::count_members() const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT COUNT(*) FROM members;");
    if (!q.s || q.step() != SQLITE_ROW) return 0;
    return q.col_int64(0);
}

namespace {
constexpr const char* kBanCols =
    "uid, username, banned_at, banned_by_uid, banned_by, reason, expires_at";
// Names and the reason are clamped as read: rows stored before the input
// caps (review A1) went out to every ban viewer at full size.
DbBan ban_from_row(const Stmt& q) {
    DbBan b;
    b.uid = q.col_int64(0);
    b.username = clamp_utf8(q.col_text(1), kMaxUsernameBytes);
    b.banned_at = q.col_int64(2);
    b.banned_by_uid = q.col_int64(3);
    b.banned_by = clamp_utf8(q.col_text(4), kMaxUsernameBytes);
    b.reason = clamp_utf8(q.col_text(5), kMaxReasonBytes);
    b.expires_at = q.col_int64(6);
    return b;
}
// Shared by is_banned / get_ban / redeem_invite (mutex held by caller):
// an expired ban is deleted on sight and reported as "not banned". By uid
// only: a legacy ban on a placeholder moves to the account that claims the
// placeholder (claim_legacy), and a name never matches a ban by itself.
bool ban_active_unlocked(sqlite3* db, int64_t uid, DbBan* out) {
    if (uid == 0) return false;
    const std::string sql = std::string("SELECT ") + kBanCols + " FROM bans WHERE uid=?1 LIMIT 1;";
    Stmt q(db, sql.c_str());
    if (!q.s) return false;
    q.bind_int64(1, uid);
    if (q.step() != SQLITE_ROW) return false;
    DbBan b = ban_from_row(q);
    if (b.expires_at != 0 && b.expires_at <= now_seconds()) {
        Stmt del(db, "DELETE FROM bans WHERE uid=?;");
        if (del.s) { del.bind_int64(1, b.uid); del.step(); }
        return false;
    }
    if (out) *out = b;
    return true;
}
} // namespace

bool CommunityDb::is_banned(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return ban_active_unlocked(db_, uid, nullptr);
}

std::optional<DbBan> CommunityDb::get_ban(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    DbBan b;
    if (!ban_active_unlocked(db_, uid, &b)) return std::nullopt;
    return b;
}

bool CommunityDb::add_ban(int64_t uid, const std::string& username,
                          int64_t banned_by_uid, const std::string& banned_by,
                          const std::string& reason,
                          int64_t expires_at) {
    if (uid == 0) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    invalidate_user_perms_(uid);
    overwrites_cache_.clear();
    voice_passes_.erase(uid);
    // Remove membership (and role assignments) and insert ban atomically.
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    {
        Stmt del(db_, "DELETE FROM channel_overwrites WHERE target_type=1 AND target_id=?;");
        if (del.s) { del.bind_text(1, std::to_string(uid)); del.step(); }
    }
    {
        Stmt del(db_, "DELETE FROM member_roles WHERE uid=?;");
        if (del.s) { del.bind_int64(1, uid); del.step(); }
    }
    {
        Stmt del(db_, "DELETE FROM members WHERE uid=?;");
        if (del.s) { del.bind_int64(1, uid); del.step(); }
    }
    bool ok = false;
    {
        Stmt ins(db_,
            "INSERT INTO bans(uid, username, banned_at, banned_by_uid, banned_by, reason, expires_at) "
            "VALUES(?, ?, ?, ?, ?, ?, ?) "
            "ON CONFLICT(uid) DO UPDATE SET "
            "  username=excluded.username, "
            "  banned_at=excluded.banned_at, "
            "  banned_by_uid=excluded.banned_by_uid, "
            "  banned_by=excluded.banned_by, "
            "  reason=excluded.reason, "
            "  expires_at=excluded.expires_at;");
        if (ins.s) {
            ins.bind_int64(1, uid);
            ins.bind_text(2, clamp_utf8(username, kMaxUsernameBytes));
            ins.bind_int64(3, now_seconds());
            ins.bind_int64(4, banned_by_uid);
            ins.bind_text(5, clamp_utf8(banned_by, kMaxUsernameBytes));
            ins.bind_text(6, clamp_utf8(reason, kMaxReasonBytes));
            ins.bind_int64(7, expires_at < 0 ? 0 : expires_at);
            ok = (ins.step() == SQLITE_DONE);
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok;
}

bool CommunityDb::remove_ban(int64_t uid) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM bans WHERE uid=?;");
    if (!q.s) return false;
    q.bind_int64(1, uid);
    return q.step() == SQLITE_DONE;
}

std::vector<DbBan> CommunityDb::list_bans(size_t limit, bool* more) const {
    if (more) *more = false;
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbBan> out;
    const int64_t now = now_seconds();
    // Sweep expired rows first so the list (and its count) is honest.
    {
        Stmt del(db_, "DELETE FROM bans WHERE expires_at != 0 AND expires_at <= ?;");
        if (del.s) { del.bind_int64(1, now); del.step(); }
    }
    const std::string sql = std::string("SELECT ") + kBanCols +
                            " FROM bans ORDER BY banned_at DESC, uid DESC LIMIT ?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, static_cast<int64_t>(std::min<size_t>(limit, INT32_MAX)) + 1);
    while (q.step() == SQLITE_ROW) out.push_back(ban_from_row(q));
    if (out.size() > limit) {
        out.pop_back();
        if (more) *more = true;
    }
    return out;
}

// --- roles + permissions ---

namespace {
DbRole role_from_row(const Stmt& q) {
    DbRole r;
    r.id = q.col_int64(0);
    r.name = q.col_text(1);
    r.color = static_cast<uint32_t>(q.col_int64(2));
    r.position = q.col_int(3);
    r.permissions = static_cast<uint64_t>(q.col_int64(4));
    r.is_default = q.col_int(5) != 0;
    r.manage_each_other = q.col_int(6) != 0;
    r.mentionable = q.col_int(7) != 0;
    return r;
}
constexpr const char* kRoleCols =
    "id, name, color, position, permissions, is_default, manage_each_other, mentionable";
} // namespace

std::vector<DbRole> CommunityDb::list_roles() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbRole> out;
    std::string sql = std::string("SELECT ") + kRoleCols +
                      " FROM roles ORDER BY position DESC, id ASC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out.push_back(role_from_row(q));
    return out;
}

std::optional<DbRole> CommunityDb::get_role_unlocked_(int64_t role_id) const {
    std::string sql = std::string("SELECT ") + kRoleCols +
                      " FROM roles WHERE id=?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_int64(1, role_id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return role_from_row(q);
}

std::optional<DbRole> CommunityDb::get_role(int64_t role_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return get_role_unlocked_(role_id);
}

int32_t CommunityDb::max_role_position_unlocked_() const {
    Stmt q(db_, "SELECT COALESCE(MAX(position), 0) FROM roles;");
    if (!q.s || q.step() != SQLITE_ROW) return 0;
    return q.col_int(0);
}

std::optional<DbRole> CommunityDb::create_role(const std::string& raw_name,
                                               uint32_t color,
                                               uint64_t permissions,
                                               bool manage_each_other,
                                               bool mentionable) {
    // Clamp here too so no future caller can store a mid-codepoint cut.
    const std::string name = clamp_utf8(raw_name, kMaxRoleNameBytes);
    if (name.empty()) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);
    invalidate_perm_cache_();   // positions shift for every role
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;   // DB1
    // New roles land at position 1, directly above `everyone`; existing
    // roles shift up one to stay dense.
    exec_sql(db_, "UPDATE roles SET position = position + 1 WHERE is_default = 0;");
    DbRole r;
    r.name = name;
    r.color = color;
    r.position = 1;
    r.permissions = permissions;
    r.manage_each_other = manage_each_other;
    r.mentionable = mentionable;
    {
        Stmt ins(db_,
            "INSERT INTO roles(name, color, position, permissions, is_default, manage_each_other, mentionable) "
            "VALUES(?, ?, 1, ?, 0, ?, ?);");
        if (!ins.s) { exec_sql(db_, "ROLLBACK;"); return std::nullopt; }
        ins.bind_text(1, name);
        ins.bind_int64(2, static_cast<int64_t>(color));
        ins.bind_int64(3, static_cast<int64_t>(permissions));
        ins.bind_int(4, manage_each_other ? 1 : 0);
        ins.bind_int(5, mentionable ? 1 : 0);
        if (ins.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); return std::nullopt; }
        r.id = sqlite3_last_insert_rowid(db_);
    }
    exec_sql(db_, "COMMIT;");
    return r;
}

bool CommunityDb::update_role(int64_t role_id,
                              const std::string& raw_name,
                              uint32_t color,
                              uint64_t permissions,
                              int32_t position,
                              bool manage_each_other,
                              bool mentionable) {
    const std::string name = clamp_utf8(raw_name, kMaxRoleNameBytes);
    std::lock_guard<std::mutex> lock(mutex_);
    auto cur = get_role_unlocked_(role_id);
    if (!cur) return false;
    invalidate_perm_cache_();

    if (cur->is_default) {
        // Only the permission bits (+ peer flag) of `everyone` are editable.
        Stmt q(db_, "UPDATE roles SET permissions=?, manage_each_other=? WHERE id=?;");
        if (!q.s) return false;
        q.bind_int64(1, static_cast<int64_t>(permissions));
        q.bind_int(2, manage_each_other ? 1 : 0);
        q.bind_int64(3, role_id);
        return q.step() == SQLITE_DONE;
    }
    if (name.empty()) return false;

    // Clamp the requested position into the valid dense range [1, N].
    const int32_t max_pos = max_role_position_unlocked_();
    int32_t new_pos = position;
    if (new_pos < 1) new_pos = 1;
    if (new_pos > max_pos) new_pos = max_pos;

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    if (new_pos != cur->position) {
        // Standard list-move: close the gap at the old slot, open one at
        // the new slot. `everyone` (position 0) is never touched.
        if (new_pos > cur->position) {
            Stmt q(db_,
                "UPDATE roles SET position = position - 1 "
                "WHERE is_default = 0 AND position > ? AND position <= ?;");
            ok = q.s != nullptr;
            if (ok) {
                q.bind_int(1, cur->position);
                q.bind_int(2, new_pos);
                ok = q.step() == SQLITE_DONE;
            }
        } else {
            Stmt q(db_,
                "UPDATE roles SET position = position + 1 "
                "WHERE is_default = 0 AND position >= ? AND position < ?;");
            ok = q.s != nullptr;
            if (ok) {
                q.bind_int(1, new_pos);
                q.bind_int(2, cur->position);
                ok = q.step() == SQLITE_DONE;
            }
        }
    }
    if (ok) {
        Stmt q(db_,
            "UPDATE roles SET name=?, color=?, permissions=?, position=?, manage_each_other=?, mentionable=? "
            "WHERE id=?;");
        ok = q.s != nullptr;
        if (ok) {
            q.bind_text(1, name);
            q.bind_int64(2, static_cast<int64_t>(color));
            q.bind_int64(3, static_cast<int64_t>(permissions));
            q.bind_int(4, new_pos);
            q.bind_int(5, manage_each_other ? 1 : 0);
            q.bind_int(6, mentionable ? 1 : 0);
            q.bind_int64(7, role_id);
            ok = q.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok;
}

bool CommunityDb::delete_role(int64_t role_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto cur = get_role_unlocked_(role_id);
    if (!cur || cur->is_default) return false;
    invalidate_perm_cache_();
    overwrites_cache_.clear();

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    {
        Stmt q(db_, "DELETE FROM channel_overwrites WHERE target_type=0 AND target_id=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_text(1, std::to_string(role_id)); ok = q.step() == SQLITE_DONE; }
    }
    if (ok) {
        Stmt q(db_, "DELETE FROM member_roles WHERE role_id=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_int64(1, role_id); ok = q.step() == SQLITE_DONE; }
    }
    if (ok) {
        Stmt q(db_, "DELETE FROM roles WHERE id=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_int64(1, role_id); ok = q.step() == SQLITE_DONE; }
    }
    if (ok) {
        // Close the gap so positions stay dense.
        Stmt q(db_,
            "UPDATE roles SET position = position - 1 "
            "WHERE is_default = 0 AND position > ?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_int(1, cur->position); ok = q.step() == SQLITE_DONE; }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok;
}

std::vector<int64_t> CommunityDb::get_member_role_ids(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<int64_t> out;
    Stmt q(db_,
        "SELECT mr.role_id FROM member_roles mr "
        "JOIN roles r ON r.id = mr.role_id "
        "WHERE mr.uid=? ORDER BY r.position DESC;");
    if (!q.s) return out;
    q.bind_int64(1, uid);
    while (q.step() == SQLITE_ROW) out.push_back(q.col_int64(0));
    return out;
}

std::vector<std::pair<int64_t, int64_t>> CommunityDb::list_all_member_roles() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::pair<int64_t, int64_t>> out;
    Stmt q(db_,
        "SELECT mr.uid, mr.role_id FROM member_roles mr "
        "JOIN roles r ON r.id = mr.role_id "
        "ORDER BY mr.uid ASC, r.position DESC;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) {
        out.emplace_back(q.col_int64(0), q.col_int64(1));
    }
    return out;
}

std::unordered_map<int64_t, std::vector<int64_t>> CommunityDb::member_role_ids_for(
        const std::vector<int64_t>& uids) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_map<int64_t, std::vector<int64_t>> out;
    // A fixed number of slots, the unused ones bound to uid 0 (nobody), so
    // every chunk reuses one cached statement.
    constexpr size_t kChunk = 100;
    static const std::string sql = [] {
        std::string s = "SELECT mr.uid, mr.role_id FROM member_roles mr "
                        "JOIN roles r ON r.id = mr.role_id WHERE mr.uid IN (";
        for (size_t i = 0; i < kChunk; ++i) s += i ? ",?" : "?";
        return s + ") ORDER BY mr.uid ASC, r.position DESC;";
    }();
    for (size_t at = 0; at < uids.size(); at += kChunk) {
        Stmt q(db_, sql.c_str());
        if (!q.s) break;
        for (size_t i = 0; i < kChunk; ++i) {
            q.bind_int64(static_cast<int>(i + 1), at + i < uids.size() ? uids[at + i] : 0);
        }
        while (q.step() == SQLITE_ROW) out[q.col_int64(0)].push_back(q.col_int64(1));
    }
    return out;
}

std::unordered_map<int64_t, int64_t> CommunityDb::role_member_counts() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_map<int64_t, int64_t> out;
    Stmt q(db_, "SELECT role_id, COUNT(*) FROM member_roles GROUP BY role_id;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out[q.col_int64(0)] = q.col_int64(1);
    return out;
}

bool CommunityDb::set_member_roles(int64_t uid, const std::vector<int64_t>& role_ids) {
    std::lock_guard<std::mutex> lock(mutex_);
    // Validate every id references an existing, non-default role before
    // touching anything.
    for (int64_t id : role_ids) {
        auto r = get_role_unlocked_(id);
        if (!r || r->is_default) return false;
    }
    invalidate_user_perms_(uid);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    {
        Stmt q(db_, "DELETE FROM member_roles WHERE uid=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_int64(1, uid); ok = q.step() == SQLITE_DONE; }
    }
    for (int64_t id : role_ids) {
        if (!ok) break;
        Stmt q(db_,
            "INSERT OR IGNORE INTO member_roles(uid, role_id) VALUES(?, ?);");
        ok = q.s != nullptr;
        if (ok) {
            q.bind_int64(1, uid);
            q.bind_int64(2, id);
            ok = q.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok;
}

const CommunityDb::PermEntry& CommunityDb::perm_entry_unlocked_(int64_t uid) const {
    auto it = perm_cache_.find(uid);
    if (it != perm_cache_.end()) return it->second;

    PermEntry e;
    if (uid != 0 && owner_cache_ == uid) {
        e.permissions = perms::kAll;
        e.level = INT32_MAX;
    } else {
        // Base bits from `everyone` + OR of the member's assigned roles,
        // the highest assigned position, and that role's peer flag (the
        // `everyone` row stands at level 0), in one pass.
        Stmt q(db_,
            "SELECT permissions, 0, manage_each_other FROM roles WHERE is_default=1 "
            "UNION ALL "
            "SELECT r.permissions, r.position, r.manage_each_other FROM roles r "
            "JOIN member_roles mr ON mr.role_id = r.id "
            "WHERE mr.uid=?1;");
        uint64_t p = 0;
        int32_t level = -1;
        bool peers = false;
        if (q.s) {
            q.bind_int64(1, uid);
            while (q.step() == SQLITE_ROW) {
                p |= static_cast<uint64_t>(q.col_int64(0));
                if (q.col_int(1) > level) {
                    level = q.col_int(1);
                    peers = q.col_int(2) != 0;
                }
            }
        }
        e.permissions = (p & perms::kAdministrator) ? perms::kAll : p;
        e.level = std::max(level, 0);
        e.manage_peers = peers;
    }
    // Bounded: entries are per user and cleared on any role change; a
    // pathological churn of users still can't grow it past this.
    if (perm_cache_.size() >= 4096) perm_cache_.clear();
    return perm_cache_.emplace(uid, e).first->second;
}

uint64_t CommunityDb::effective_permissions_unlocked_(int64_t uid) const {
    return perm_entry_unlocked_(uid).permissions;
}

uint64_t CommunityDb::effective_permissions(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return effective_permissions_unlocked_(uid);
}

bool CommunityDb::has_permission(int64_t uid, uint64_t perm) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return (effective_permissions_unlocked_(uid) & perm) == perm;
}

int32_t CommunityDb::member_level(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return perm_entry_unlocked_(uid).level;
}

bool CommunityDb::are_peers(int64_t a, int64_t b) const {
    if (a == 0 || b == 0 || a == b) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    if (a == owner_cache_ || b == owner_cache_) return false;
    const PermEntry ea = perm_entry_unlocked_(a);
    const PermEntry& eb = perm_entry_unlocked_(b);
    // Same level ⇒ same highest role (positions are unique), so one flag.
    return ea.level == eb.level && ea.manage_peers;
}

// --- permissions v2: per-channel overwrites ---

const std::vector<DbOverwrite>& CommunityDb::overwrites_unlocked_(const std::string& channel_id) const {
    auto it = overwrites_cache_.find(channel_id);
    if (it != overwrites_cache_.end()) return it->second;
    std::vector<DbOverwrite> rows;
    Stmt q(db_,
        "SELECT channel_id, target_type, target_id, allow, deny "
        "FROM channel_overwrites WHERE channel_id=?;");
    if (q.s) {
        q.bind_text(1, channel_id);
        while (q.step() == SQLITE_ROW) {
            DbOverwrite ow;
            ow.channel_id = q.col_text(0);
            ow.target_type = q.col_int(1);
            ow.target_id = q.col_text(2);
            ow.allow = static_cast<uint64_t>(q.col_int64(3));
            ow.deny = static_cast<uint64_t>(q.col_int64(4));
            rows.push_back(std::move(ow));
        }
    }
    if (overwrites_cache_.size() >= 4096) overwrites_cache_.clear();
    return overwrites_cache_.emplace(channel_id, std::move(rows)).first->second;
}

std::vector<DbOverwrite> CommunityDb::list_overwrites(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return overwrites_unlocked_(overwrite_source_unlocked_(channel_id));
}

// --- permissions v3: category sync ---

void CommunityDb::rebuild_channel_layout_unlocked_() const {
    parent_of_.clear();
    synced_of_.clear();
    category_sync_of_.clear();
    Stmt q(db_, "SELECT id, type, perm_synced, category_sync FROM channels ORDER BY position ASC, id ASC;");
    if (q.s) {
        std::string current;   // nearest CATEGORY above
        while (q.step() == SQLITE_ROW) {
            const std::string id = q.col_text(0);
            if (q.col_int(1) == 2) {
                current = id;
                parent_of_[id] = "";
                synced_of_[id] = false;
                category_sync_of_[id] = q.col_int(3) != 0;
            } else {
                parent_of_[id] = current;
                synced_of_[id] = q.col_int(2) != 0;
            }
        }
    }
    layout_valid_ = true;
}

void CommunityDb::invalidate_channel_layout_() {
    layout_valid_ = false;
    channel_perm_cache_.clear();
}

std::string CommunityDb::parent_category_unlocked_(const std::string& channel_id) const {
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    auto it = parent_of_.find(channel_id);
    return it == parent_of_.end() ? std::string() : it->second;
}

std::string CommunityDb::overwrite_source_unlocked_(const std::string& channel_id) const {
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    auto p = parent_of_.find(channel_id);
    if (p == parent_of_.end() || p->second.empty()) return channel_id;
    auto sy = synced_of_.find(channel_id);
    if (sy == synced_of_.end() || !sy->second) return channel_id;
    // Belt and braces next to the invariant: a category that doesn't sync
    // is never a source.
    auto cs = category_sync_of_.find(p->second);
    return (cs != category_sync_of_.end() && cs->second) ? p->second : channel_id;
}

void CommunityDb::enforce_sync_invariant_unlocked_() {
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    std::vector<std::string> stray;
    for (const auto& [id, synced] : synced_of_) {
        if (synced && overwrite_source_unlocked_(id) == id) stray.push_back(id);
    }
    if (stray.empty()) return;
    // A synced channel has no rows of its own and followed nothing, so
    // unsyncing it changes nothing it allows.
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;   // DB1
    bool ok = true;
    for (const auto& id : stray) {
        Stmt q(db_, "UPDATE channels SET perm_synced=0 WHERE id=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_text(1, id); ok = q.step() == SQLITE_DONE; }
        if (!ok) break;
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    invalidate_channel_layout_();
}

std::string CommunityDb::parent_category(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return parent_category_unlocked_(channel_id);
}

std::vector<std::string> CommunityDb::synced_children(const std::string& category_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::string> out;
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    for (const auto& [id, parent] : parent_of_) {
        if (parent == category_id && overwrite_source_unlocked_(id) == category_id) out.push_back(id);
    }
    return out;
}

std::vector<std::string> CommunityDb::category_children(const std::string& category_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::string> out;
    Stmt q(db_, "SELECT id FROM channels ORDER BY position ASC, id ASC;");
    if (!q.s) return out;
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    while (q.step() == SQLITE_ROW) {
        std::string id = q.col_text(0);
        auto p = parent_of_.find(id);
        if (p != parent_of_.end() && p->second == category_id) out.push_back(std::move(id));
    }
    return out;
}

namespace {
// Writes `rows` as `channel_id`'s own overwrites (replacing any) and sets
// perm_synced. Caller holds the mutex and the transaction.
bool write_own_overwrites(sqlite3* db, const std::string& channel_id,
                          const std::vector<DbOverwrite>& rows, bool synced) {
    {
        Stmt del(db, "DELETE FROM channel_overwrites WHERE channel_id=?;");
        if (!del.s) return false;
        del.bind_text(1, channel_id);
        if (del.step() != SQLITE_DONE) return false;
    }
    for (const auto& ow : rows) {
        Stmt ins(db,
            "INSERT INTO channel_overwrites(channel_id, target_type, target_id, allow, deny) "
            "VALUES(?, ?, ?, ?, ?);");
        if (!ins.s) return false;
        ins.bind_text(1, channel_id);
        ins.bind_int(2, ow.target_type);
        ins.bind_text(3, ow.target_id);
        ins.bind_int64(4, static_cast<int64_t>(ow.allow));
        ins.bind_int64(5, static_cast<int64_t>(ow.deny));
        if (ins.step() != SQLITE_DONE) return false;
    }
    Stmt upd(db, "UPDATE channels SET perm_synced=? WHERE id=?;");
    if (!upd.s) return false;
    upd.bind_int(1, synced ? 1 : 0);
    upd.bind_text(2, channel_id);
    return upd.step() == SQLITE_DONE;
}
} // namespace

bool CommunityDb::sync_channel_permissions(const std::string& channel_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    auto p = parent_of_.find(channel_id);
    if (p == parent_of_.end() || p->second.empty()) return false;   // unknown / category / uncategorized
    if (auto cs = category_sync_of_.find(p->second);
        cs == category_sync_of_.end() || !cs->second) return false;  // a plain group
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    const bool ok = write_own_overwrites(db_, channel_id, {}, /*synced=*/true);
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    overwrites_cache_.erase(channel_id);
    invalidate_channel_layout_();
    return ok;
}

bool CommunityDb::set_category_sync(const std::string& category_id, bool on) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    auto cs = category_sync_of_.find(category_id);
    if (cs == category_sync_of_.end()) return false;   // unknown / not a category
    if (cs->second == on) return true;
    // Turning it off: whoever follows the category keeps its rows as
    // their own — no channel changes what it allows.
    std::vector<std::string> followers;
    std::vector<DbOverwrite> rows;
    if (!on) {
        for (const auto& [id, parent] : parent_of_) {
            if (parent == category_id && overwrite_source_unlocked_(id) == category_id) followers.push_back(id);
        }
        if (!followers.empty()) rows = overwrites_unlocked_(category_id);
    }
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    for (const auto& id : followers) {
        ok = write_own_overwrites(db_, id, rows, /*synced=*/false);
        overwrites_cache_.erase(id);
        if (!ok) break;
    }
    if (ok) {
        Stmt q(db_, "UPDATE channels SET category_sync=? WHERE id=? AND type=2;");
        ok = q.s != nullptr;
        if (ok) { q.bind_int(1, on ? 1 : 0); q.bind_text(2, category_id); ok = q.step() == SQLITE_DONE; }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    invalidate_channel_layout_();
    return ok;
}

bool CommunityDb::restore_channel_overwrites(const std::string& channel_id,
                                             const std::vector<DbOverwrite>& rows) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    const bool ok = write_own_overwrites(db_, channel_id, rows, /*synced=*/false);
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    overwrites_cache_.erase(channel_id);
    invalidate_channel_layout_();
    return ok;
}

// --- permissions v3: voice passes ---

void CommunityDb::grant_voice_pass(int64_t uid, const std::string& channel_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    voice_passes_[uid].insert(channel_id);
    channel_perm_cache_.erase(uid);
}

bool CommunityDb::revoke_voice_pass(int64_t uid, const std::string& channel_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = voice_passes_.find(uid);
    if (it == voice_passes_.end() || it->second.erase(channel_id) == 0) return false;
    if (it->second.empty()) voice_passes_.erase(it);
    channel_perm_cache_.erase(uid);
    return true;
}

bool CommunityDb::has_voice_pass(int64_t uid, const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = voice_passes_.find(uid);
    return it != voice_passes_.end() && it->second.count(channel_id) > 0;
}

bool CommunityDb::set_overwrite(const DbOverwrite& in) {
    std::lock_guard<std::mutex> lock(mutex_);
    bool is_category = false;
    {
        Stmt q(db_, "SELECT type FROM channels WHERE id=?;");
        if (!q.s) return false;
        q.bind_text(1, in.channel_id);
        if (q.step() != SQLITE_ROW) return false;
        is_category = q.col_int(0) == 2;
    }
    if (in.target_type == 0) {
        int64_t rid = 0;
        try { rid = std::stoll(in.target_id); } catch (...) { return false; }
        if (!get_role_unlocked_(rid)) return false;
    } else if (in.target_type == 1) {
        // Member rows name the uid in decimal.
        int64_t uid = 0;
        try { uid = std::stoll(in.target_id); } catch (...) { return false; }
        Stmt q(db_, "SELECT 1 FROM members WHERE uid=?;");
        if (!q.s) return false;
        q.bind_int64(1, uid);
        if (q.step() != SQLITE_ROW) return false;
    } else {
        return false;
    }
    const uint64_t deny = in.deny & perms::kKnownMask;
    const uint64_t allow = (in.allow & perms::kKnownMask) & ~deny;

    // Category sync (v3): editing a synced channel first copies the
    // category's rows onto it (same effective result), and any write
    // leaves a non-category channel unsynced.
    const std::string source = overwrite_source_unlocked_(in.channel_id);
    std::vector<DbOverwrite> inherited;
    if (source != in.channel_id) inherited = overwrites_unlocked_(source);

    overwrites_cache_.erase(in.channel_id);
    invalidate_channel_layout_();

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    if (!inherited.empty()) ok = write_own_overwrites(db_, in.channel_id, inherited, /*synced=*/false);
    if (ok && !is_category) {
        Stmt q(db_, "UPDATE channels SET perm_synced=0 WHERE id=?;");
        ok = q.s != nullptr;
        if (ok) { q.bind_text(1, in.channel_id); ok = q.step() == SQLITE_DONE; }
    }
    if (ok && allow == 0 && deny == 0) {
        Stmt q(db_,
            "DELETE FROM channel_overwrites "
            "WHERE channel_id=? AND target_type=? AND target_id=?;");
        ok = q.s != nullptr;
        if (ok) {
            q.bind_text(1, in.channel_id);
            q.bind_int(2, in.target_type);
            q.bind_text(3, in.target_id);
            ok = q.step() == SQLITE_DONE;
        }
    } else if (ok) {
        Stmt q(db_,
            "INSERT INTO channel_overwrites(channel_id, target_type, target_id, allow, deny) "
            "VALUES(?, ?, ?, ?, ?) "
            "ON CONFLICT(channel_id, target_type, target_id) DO UPDATE SET "
            "  allow=excluded.allow, deny=excluded.deny;");
        ok = q.s != nullptr;
        if (ok) {
            q.bind_text(1, in.channel_id);
            q.bind_int(2, in.target_type);
            q.bind_text(3, in.target_id);
            q.bind_int64(4, static_cast<int64_t>(allow));
            q.bind_int64(5, static_cast<int64_t>(deny));
            ok = q.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    overwrites_cache_.erase(in.channel_id);
    invalidate_channel_layout_();
    return ok;
}

uint64_t CommunityDb::channel_permissions_unlocked_(int64_t uid,
                                                    const std::string& channel_id) const {
    // A channel that doesn't exist resolves to nothing and is never
    // cached: the ids come from requests, and caching misses let anyone
    // fill the cache with made-up ids (it was capped per user only after
    // the fact, and each id could be ~2 MB). The layout map knows every
    // channel and is rebuilt on create / delete.
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    if (parent_of_.find(channel_id) == parent_of_.end()) return 0;

    auto& per_user = channel_perm_cache_[uid];
    if (auto it = per_user.find(channel_id); it != per_user.end()) return it->second;

    uint64_t result = 0;
    const PermEntry& base = perm_entry_unlocked_(uid);
    if (base.permissions == perms::kAll) {
        result = perms::kAll;   // owner / ADMINISTRATOR bypass overwrites
    } else {
        // Member overwrites name the uid in decimal (role rows the role id).
        const std::string me = std::to_string(uid);
        std::set<std::string> my_roles;
        {
            Stmt q(db_, "SELECT role_id FROM member_roles WHERE uid=?;");
            if (q.s) {
                q.bind_int64(1, uid);
                while (q.step() == SQLITE_ROW) my_roles.insert(std::to_string(q.col_int64(0)));
            }
        }
        std::string everyone_id;
        {
            Stmt q(db_, "SELECT id FROM roles WHERE is_default=1;");
            if (q.s && q.step() == SQLITE_ROW) everyone_id = std::to_string(q.col_int64(0));
        }
        uint64_t p = base.permissions;
        uint64_t ev_allow = 0, ev_deny = 0, role_allow = 0, role_deny = 0, me_allow = 0, me_deny = 0;
        // A synced channel resolves through its category's rows (v3).
        for (const auto& ow : overwrites_unlocked_(overwrite_source_unlocked_(channel_id))) {
            if (ow.target_type == 0) {
                if (ow.target_id == everyone_id) { ev_allow |= ow.allow; ev_deny |= ow.deny; }
                else if (my_roles.count(ow.target_id)) { role_allow |= ow.allow; role_deny |= ow.deny; }
            } else if (ow.target_id == me) {
                me_allow |= ow.allow; me_deny |= ow.deny;
            }
        }
        p = (p & ~ev_deny) | ev_allow;
        p = (p & ~role_deny) | role_allow;
        p = (p & ~me_deny) | me_allow;
        // Voice pass (v3): moved here by a moderator — VIEW + CONNECT while
        // in it; every other bit still follows the chain above.
        if (auto vp = voice_passes_.find(uid);
            vp != voice_passes_.end() && vp->second.count(channel_id)) {
            p |= perms::kViewChannel | perms::kConnectVoice;
        }
        result = (p & perms::kViewChannel) ? p : 0;
    }
    if (per_user.size() >= 1024) per_user.clear();
    per_user.emplace(channel_id, result);
    return result;
}

uint64_t CommunityDb::channel_permissions(int64_t uid, const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return channel_permissions_unlocked_(uid, channel_id);
}

bool CommunityDb::has_channel_permission(int64_t uid, const std::string& channel_id, uint64_t perm) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return (channel_permissions_unlocked_(uid, channel_id) & perm) == perm;
}

namespace {
// Invites with the creator's current name (members) and the name a
// personal invite was made out to.
constexpr const char* kInviteSelect =
    "SELECT i.code, i.created_by_uid, COALESCE(m.username, ''), i.created_at, i.expires_at, "
    "       i.max_uses, i.uses, i.for_uid, i.for_user "
    "FROM invites i LEFT JOIN members m ON m.uid = i.created_by_uid ";
DbInvite invite_from_row(const Stmt& q) {
    DbInvite inv;
    inv.code = q.col_text(0);
    inv.created_by_uid = q.col_int64(1);
    inv.created_by = q.col_text(2);
    inv.created_at = q.col_int64(3);
    inv.expires_at = q.col_int64(4);
    inv.max_uses = q.col_int(5);
    inv.uses = q.col_int(6);
    inv.for_uid = q.col_int64(7);
    inv.for_user = clamp_utf8(q.col_text(8), kMaxUsernameBytes);
    return inv;
}
} // namespace

std::optional<DbInvite> CommunityDb::create_invite(int64_t created_by_uid,
                                                   int64_t expires_at,
                                                   int32_t max_uses,
                                                   int64_t for_uid,
                                                   const std::string& for_user) {
    std::lock_guard<std::mutex> lock(mutex_);
    std::string creator;
    {
        Stmt q(db_, "SELECT username FROM members WHERE uid=?;");
        if (q.s) { q.bind_int64(1, created_by_uid); if (q.step() == SQLITE_ROW) creator = q.col_text(0); }
    }

    // Retry a handful of times on the astronomically unlikely event of a code
    // collision (10 chars of Crockford base32 ~= 2^50 entropy).
    for (int attempt = 0; attempt < 8; ++attempt) {
        DbInvite inv;
        inv.code = random_invite_code();
        inv.created_by_uid = created_by_uid;
        inv.created_by = creator;
        inv.created_at = now_seconds();
        inv.expires_at = expires_at;
        inv.max_uses = max_uses;
        inv.uses = 0;
        inv.for_uid = for_uid;
        inv.for_user = for_uid ? for_user : std::string();

        Stmt ins(db_,
            "INSERT INTO invites(code, created_by, created_by_uid, created_at, expires_at, "
            "  max_uses, uses, for_user, for_uid) "
            "VALUES(?, ?, ?, ?, ?, ?, 0, ?, ?);");
        if (!ins.s) return std::nullopt;
        ins.bind_text(1, inv.code);
        ins.bind_text(2, inv.created_by);
        ins.bind_int64(3, inv.created_by_uid);
        ins.bind_int64(4, inv.created_at);
        ins.bind_int64(5, inv.expires_at);
        ins.bind_int(6, inv.max_uses);
        ins.bind_text(7, inv.for_user);
        ins.bind_int64(8, inv.for_uid);
        int rc = ins.step();
        if (rc == SQLITE_DONE) return inv;
        if (rc != SQLITE_CONSTRAINT) {
            std::cerr << "[DB] create_invite failed: "
                      << sqlite3_errmsg(db_) << "\n";
            return std::nullopt;
        }
        // On constraint violation (duplicate code), fall through to retry.
    }
    return std::nullopt;
}

std::optional<DbInvite> CommunityDb::find_personal_invite(int64_t created_by_uid, int64_t for_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string sql = std::string(kInviteSelect) +
        "WHERE i.created_by_uid=? AND i.for_uid=? "
        "  AND (i.expires_at = 0 OR i.expires_at > ?) AND (i.max_uses = 0 OR i.uses < i.max_uses) "
        "ORDER BY i.created_at DESC LIMIT 1;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_int64(1, created_by_uid);
    q.bind_int64(2, for_uid);
    q.bind_int64(3, now_seconds());
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return invite_from_row(q);
}

std::vector<DbInvite> CommunityDb::list_invites() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbInvite> out;
    const std::string sql = std::string(kInviteSelect) + "ORDER BY i.created_at DESC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out.push_back(invite_from_row(q));
    return out;
}

std::vector<DbInvite> CommunityDb::list_invites(int64_t created_by_uid, size_t limit, bool* more) const {
    if (more) *more = false;
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbInvite> out;
    const std::string sql = std::string(kInviteSelect) +
        (created_by_uid != 0 ? "WHERE i.created_by_uid = ?2 " : "") +
        "ORDER BY i.created_at DESC, i.code LIMIT ?1;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, static_cast<int64_t>(std::min<size_t>(limit, INT32_MAX)) + 1);
    if (created_by_uid != 0) q.bind_int64(2, created_by_uid);
    while (q.step() == SQLITE_ROW) out.push_back(invite_from_row(q));
    if (out.size() > limit) {
        out.pop_back();
        if (more) *more = true;
    }
    return out;
}

bool CommunityDb::revoke_invite(const std::string& code) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM invites WHERE code=?;");
    if (!q.s) return false;
    q.bind_text(1, code);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

InviteResult CommunityDb::redeem_invite(const std::string& code,
                                        int64_t redeeming_uid,
                                        const std::string& redeeming_name,
                                        DbInvite* out_invite) {
    std::lock_guard<std::mutex> lock(mutex_);

    // Ban check first — banned users can never redeem, regardless of invite.
    if (ban_active_unlocked(db_, redeeming_uid, nullptr)) return InviteResult::Banned;

    // If already a member, the invite code is moot — treat as success and skip
    // the uses increment so invites aren't wasted on double-joins.
    {
        Stmt q(db_, "SELECT 1 FROM members WHERE uid=?;");
        if (q.s) {
            q.bind_int64(1, redeeming_uid);
            if (q.step() == SQLITE_ROW) return InviteResult::AlreadyMember;
        }
    }

    // Not guarded like the other transactions (DB1): each path here performs a
    // single mutation (one UPDATE or one DELETE), so an unchecked BEGIN can't
    // leave partial state, and with the busy_timeout the statement still lands
    // atomically under external contention rather than failing spuriously.
    exec_sql(db_, "BEGIN IMMEDIATE;");

    DbInvite inv;
    {
        const std::string sql = std::string(kInviteSelect) + "WHERE i.code=?;";
        Stmt q(db_, sql.c_str());
        if (!q.s) { exec_sql(db_, "ROLLBACK;"); return InviteResult::Unknown; }
        q.bind_text(1, code);
        if (q.step() != SQLITE_ROW) { exec_sql(db_, "ROLLBACK;"); return InviteResult::Unknown; }
        inv = invite_from_row(q);
    }

    // A personal invite only admits the account it was made for — and isn't
    // spent by anyone else trying it.
    if (inv.for_uid != 0 && inv.for_uid != redeeming_uid) {
        exec_sql(db_, "ROLLBACK;");
        return InviteResult::NotForYou;
    }

    int64_t now = now_seconds();
    if (inv.expires_at > 0 && inv.expires_at <= now) {
        // Lazy-delete expired invites so list_invites stays clean.
        Stmt del(db_, "DELETE FROM invites WHERE code=?;");
        if (del.s) { del.bind_text(1, code); del.step(); }
        exec_sql(db_, "COMMIT;");
        return InviteResult::Expired;
    }

    if (inv.max_uses > 0 && inv.uses >= inv.max_uses) {
        Stmt del(db_, "DELETE FROM invites WHERE code=?;");
        if (del.s) { del.bind_text(1, code); del.step(); }
        exec_sql(db_, "COMMIT;");
        return InviteResult::Exhausted;
    }

    // Increment uses; delete if this redemption exhausts it.
    inv.uses += 1;
    if (inv.max_uses > 0 && inv.uses >= inv.max_uses) {
        Stmt del(db_, "DELETE FROM invites WHERE code=?;");
        if (del.s) { del.bind_text(1, code); del.step(); }
    } else {
        Stmt upd(db_, "UPDATE invites SET uses=? WHERE code=?;");
        if (upd.s) {
            upd.bind_int(1, inv.uses);
            upd.bind_text(2, code);
            upd.step();
        }
    }

    exec_sql(db_, "COMMIT;");
    if (out_invite) *out_invite = inv;
    return InviteResult::Ok;
}

std::vector<DbChannel> CommunityDb::list_channels() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbChannel> out;
    Stmt q(db_,
        "SELECT id, name, type, position, voice_bitrate_kbps, "
        "  retention_days_text, retention_days_image, retention_days_video, "
        "  retention_days_document, retention_days_audio, slowmode_seconds, encrypted, perm_synced, "
        "  category_sync, topic, default_auto_archive_minutes, default_forum_sort, require_forum_tag, "
        "  COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = channels.id), 0), "
        "  voice_user_limit "
        "FROM channels ORDER BY position ASC, id ASC;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) {
        DbChannel c;
        c.id = q.col_text(0);
        c.name = q.col_text(1);
        c.type = q.col_int(2);
        c.position = q.col_int(3);
        c.voice_bitrate_kbps = q.col_int(4);
        c.retention_days_text     = q.col_int(5);
        c.retention_days_image    = q.col_int(6);
        c.retention_days_video    = q.col_int(7);
        c.retention_days_document = q.col_int(8);
        c.retention_days_audio    = q.col_int(9);
        c.slowmode_seconds        = q.col_int(10);
        c.encrypted               = q.col_int(11) != 0;
        c.perm_synced             = q.col_int(12) != 0;
        c.category_sync           = q.col_int(13) != 0;
        c.topic                   = q.col_text(14);
        c.default_auto_archive_minutes = q.col_int(15);
        c.default_forum_sort      = q.col_int(16);
        c.require_forum_tag       = q.col_int(17) != 0;
        c.last_message_id         = q.col_int64(18);
        c.voice_user_limit        = q.col_int(19);
        out.push_back(std::move(c));
    }
    return out;
}

std::optional<DbChannel> CommunityDb::get_channel(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "SELECT id, name, type, position, voice_bitrate_kbps, "
        "  retention_days_text, retention_days_image, retention_days_video, "
        "  retention_days_document, retention_days_audio, slowmode_seconds, encrypted, perm_synced, "
        "  category_sync, topic, default_auto_archive_minutes, default_forum_sort, require_forum_tag, "
        "  COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = channels.id), 0), "
        "  voice_user_limit "
        "FROM channels WHERE id=?;");
    if (!q.s) return std::nullopt;
    q.bind_text(1, channel_id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    DbChannel c;
    c.id = q.col_text(0);
    c.name = q.col_text(1);
    c.type = q.col_int(2);
    c.position = q.col_int(3);
    c.voice_bitrate_kbps = q.col_int(4);
    c.retention_days_text     = q.col_int(5);
    c.retention_days_image    = q.col_int(6);
    c.retention_days_video    = q.col_int(7);
    c.retention_days_document = q.col_int(8);
    c.retention_days_audio    = q.col_int(9);
    c.slowmode_seconds        = q.col_int(10);
    c.encrypted               = q.col_int(11) != 0;
    c.perm_synced             = q.col_int(12) != 0;
    c.category_sync           = q.col_int(13) != 0;
    c.topic                   = q.col_text(14);
    c.default_auto_archive_minutes = q.col_int(15);
    c.default_forum_sort      = q.col_int(16);
    c.require_forum_tag       = q.col_int(17) != 0;
    c.last_message_id         = q.col_int64(18);
    c.voice_user_limit        = q.col_int(19);
    return c;
}

namespace {
// Filesystem-safe slug for channel ids: lowercase alnum with single
// dashes, trimmed, capped at kMaxChannelSlugBytes. The id doubles as the
// channel's attachment directory name, so nothing outside [a-z0-9-]
// survives.
std::string slugify_channel_name(const std::string& name) {
    std::string out;
    out.reserve(name.size());
    bool last_dash = true;  // suppress a leading dash
    for (char c : name) {
        const unsigned char uc = static_cast<unsigned char>(c);
        if ((uc >= 'a' && uc <= 'z') || (uc >= '0' && uc <= '9')) {
            out.push_back(static_cast<char>(uc));
            last_dash = false;
        } else if (uc >= 'A' && uc <= 'Z') {
            out.push_back(static_cast<char>(uc - 'A' + 'a'));
            last_dash = false;
        } else if (!last_dash) {
            out.push_back('-');
            last_dash = true;
        }
        if (out.size() >= kMaxChannelSlugBytes) break;
    }
    while (!out.empty() && out.back() == '-') out.pop_back();
    if (out.empty()) out = "channel";
    return out;
}
} // namespace

std::optional<DbChannel> CommunityDb::create_channel(const std::string& raw_name,
                                                     int32_t type,
                                                     int32_t voice_bitrate_kbps,
                                                     const std::string& category_id,
                                                     bool encrypted,
                                                     int32_t voice_user_limit) {
    const std::string name = clamp_utf8(raw_name, kMaxChannelNameBytes);
    if (name.empty() || (type != 0 && type != 1 && type != 2 && type != 3)) return std::nullopt;
    const int32_t clamped_user_limit = type == 1 ? std::clamp(voice_user_limit, 0, 100) : 0;
    std::lock_guard<std::mutex> lock(mutex_);

    // Unique id: the slug, or slug-2, slug-3... on collision (at most
    // "-999": kMaxChannelIdBytes leaves room for exactly that).
    const std::string base = slugify_channel_name(name);
    std::string id = base;
    for (int suffix = 2; suffix < 1000; ++suffix) {
        Stmt q(db_, "SELECT 1 FROM channels WHERE id=?;");
        if (!q.s) return std::nullopt;
        q.bind_text(1, id);
        if (q.step() != SQLITE_ROW) break;
        id = base + "-" + std::to_string(suffix);
    }

    // Compute the insertion INDEX in the ordered list (see the header
    // comment). Deletions leave gaps in the stored positions, so index
    // space and position space diverge — the insert below renumbers
    // every row densely (0..N) rather than shifting stored positions,
    // which healed a bug where "append at end" landed mid-list after a
    // delete.
    struct Row { std::string id; int32_t type; };
    std::vector<Row> rows;
    {
        Stmt q(db_,
            "SELECT id, type FROM channels ORDER BY position ASC, id ASC;");
        if (!q.s) return std::nullopt;
        while (q.step() == SQLITE_ROW) {
            rows.push_back({ q.col_text(0), q.col_int(1) });
        }
    }

    size_t idx = rows.size();  // default: very end
    if (type != 2) {
        if (category_id.empty()) {
            // End of the uncategorized area = first CATEGORY row.
            for (size_t i = 0; i < rows.size(); ++i) {
                if (rows[i].type == 2) { idx = i; break; }
            }
        } else {
            // End of the target category's block = the next CATEGORY
            // row after it.
            bool found = false;
            idx = rows.size();
            for (size_t i = 0; i < rows.size(); ++i) {
                if (!found) {
                    if (rows[i].id == category_id && rows[i].type == 2) {
                        found = true;
                    }
                } else if (rows[i].type == 2) {
                    idx = i;
                    break;
                }
            }
            if (!found) return std::nullopt;  // unknown category
        }
    }

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;   // DB1
    bool ok = true;
    // Dense renumber around the insertion point: rows before idx keep
    // 0..idx-1, rows from idx on move to idx+1.., the new row takes idx.
    for (size_t i = 0; i < rows.size() && ok; ++i) {
        Stmt upd(db_, "UPDATE channels SET position=? WHERE id=?;");
        ok = upd.s != nullptr;
        if (ok) {
            upd.bind_int(1, static_cast<int32_t>(i < idx ? i : i + 1));
            upd.bind_text(2, rows[i].id);
            ok = upd.step() == SQLITE_DONE;
        }
    }
    // A new channel inside a syncing category follows it from the start
    // (v3); anywhere else it starts with no permissions of its own.
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    const auto cat_sync = category_sync_of_.find(category_id);
    const bool start_synced = type != 2 && cat_sync != category_sync_of_.end() && cat_sync->second;
    if (ok) {
        Stmt ins(db_,
            "INSERT INTO channels(id, name, type, position, voice_bitrate_kbps, perm_synced, encrypted, voice_user_limit) "
            "VALUES(?, ?, ?, ?, ?, ?, ?, ?);");
        ok = ins.s != nullptr;
        if (ok) {
            ins.bind_text(1, id);
            ins.bind_text(2, name);
            ins.bind_int(3, type);
            ins.bind_int(4, static_cast<int32_t>(idx));
            ins.bind_int(5, type == 1 ? voice_bitrate_kbps : 0);
            ins.bind_int(6, start_synced ? 1 : 0);
            // Text channels only; fixed for the channel's life.
            ins.bind_int(7, type == 0 && encrypted ? 1 : 0);
            ins.bind_int(8, clamped_user_limit);
            ok = ins.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (!ok) return std::nullopt;
    normalize_channel_order_();
    // Drop cached channel-permission resolutions: any user who probed this
    // slug before it existed cached a "(user, id) → 0" (VIEW denied) entry,
    // which would keep the freshly-created channel invisible to them until an
    // unrelated cache-clearing mutation. A delete+recreate under the same
    // slug is the common trigger (D1). The new row also shifts the
    // category layout (it starts synced to its category).
    invalidate_channel_layout_();

    DbChannel c;
    c.id = id;
    c.name = name;
    c.type = type;
    c.position = static_cast<int32_t>(idx);
    c.voice_bitrate_kbps = type == 1 ? voice_bitrate_kbps : 0;
    c.voice_user_limit = clamped_user_limit;
    c.perm_synced = start_synced;
    c.encrypted = type == 0 && encrypted;
    return c;
}

void CommunityDb::normalize_channel_order_() {
    struct Row { std::string id; int32_t type; };
    std::vector<Row> rows;
    {
        Stmt q(db_,
            "SELECT id, type FROM channels ORDER BY position ASC, id ASC;");
        if (!q.s) return;
        while (q.step() == SQLITE_ROW) {
            rows.push_back({ q.col_text(0), q.col_int(1) });
        }
    }

    // Rebuild the order group by group: text channels first, then
    // voice, each keeping their relative order; category headers
    // delimit the groups and stay where they are.
    std::vector<std::string> out;
    out.reserve(rows.size());
    auto flush_group = [&](size_t start, size_t end) {
        for (size_t j = start; j < end; ++j) {
            if (rows[j].type == 0 || rows[j].type == 3) out.push_back(rows[j].id);
        }
        for (size_t j = start; j < end; ++j) {
            if (rows[j].type == 1) out.push_back(rows[j].id);
        }
    };
    size_t group_start = 0;
    for (size_t j = 0; j < rows.size(); ++j) {
        if (rows[j].type == 2) {
            flush_group(group_start, j);
            out.push_back(rows[j].id);
            group_start = j + 1;
        }
    }
    flush_group(group_start, rows.size());

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;   // DB1
    bool ok = true;
    for (size_t i = 0; i < out.size() && ok; ++i) {
        Stmt upd(db_, "UPDATE channels SET position=? WHERE id=?;");
        ok = upd.s != nullptr;
        if (ok) {
            upd.bind_int(1, static_cast<int32_t>(i));
            upd.bind_text(2, out[i]);
            ok = upd.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    invalidate_channel_layout_();
}

bool CommunityDb::reorder_channels(const std::vector<std::string>& ordered_ids) {
    std::lock_guard<std::mutex> lock(mutex_);

    // The requested set must exactly match the table — same count, no
    // unknowns, no duplicates — so a reorder raced by a create/delete
    // fails whole instead of scrambling positions.
    {
        std::set<std::string> requested(ordered_ids.begin(), ordered_ids.end());
        if (requested.size() != ordered_ids.size()) return false;
        std::set<std::string> current;
        Stmt q(db_, "SELECT id FROM channels;");
        if (!q.s) return false;
        while (q.step() == SQLITE_ROW) current.insert(q.col_text(0));
        if (current != requested) return false;
    }

    // Who follows which category before the move (v3).
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    std::vector<std::pair<std::string, std::string>> followed;   // channel → category
    for (const auto& [id, parent] : parent_of_) {
        if (!parent.empty() && overwrite_source_unlocked_(id) == parent) followed.emplace_back(id, parent);
    }

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;   // DB1
    bool ok = true;
    for (size_t i = 0; i < ordered_ids.size() && ok; ++i) {
        Stmt upd(db_, "UPDATE channels SET position=? WHERE id=?;");
        ok = upd.s != nullptr;
        if (ok) {
            upd.bind_int(1, static_cast<int32_t>(i));
            upd.bind_text(2, ordered_ids[i]);
            ok = upd.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    invalidate_channel_layout_();
    if (!ok) return false;
    normalize_channel_order_();

    // A move never changes what a channel allows: one that followed a
    // category and now sits under another (or none) keeps that category's
    // rows as its own. Syncing with the new category is a separate,
    // explicit CHANNEL_PERMISSIONS_SYNC_REQ (the client asks on drop).
    rebuild_channel_layout_unlocked_();
    std::vector<std::pair<std::string, std::string>> moved;
    for (const auto& [id, old_parent] : followed) {
        if (parent_category_unlocked_(id) != old_parent) moved.emplace_back(id, old_parent);
    }
    if (!moved.empty() && exec_sql(db_, "BEGIN IMMEDIATE;")) {
        bool kept = true;
        for (const auto& [id, old_parent] : moved) {
            const std::vector<DbOverwrite> rows = overwrites_unlocked_(old_parent);
            kept = write_own_overwrites(db_, id, rows, /*synced=*/false);
            overwrites_cache_.erase(id);
            if (!kept) break;
        }
        exec_sql(db_, kept ? "COMMIT;" : "ROLLBACK;");
        invalidate_channel_layout_();
    }
    enforce_sync_invariant_unlocked_();
    return true;
}

bool CommunityDb::rename_channel(const std::string& channel_id,
                                 const std::string& raw_name) {
    const std::string name = clamp_utf8(raw_name, kMaxChannelNameBytes);
    if (name.empty()) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE channels SET name=? WHERE id=?;");
    if (!q.s) return false;
    q.bind_text(1, name);
    q.bind_text(2, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

int64_t CommunityDb::count_channels_of_type(int32_t type) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT COUNT(*) FROM channels WHERE type=?;");
    if (!q.s) return 0;
    q.bind_int(1, type);
    if (q.step() != SQLITE_ROW) return 0;
    return q.col_int64(0);
}

std::optional<CommunityDb::WipeChannelResult> CommunityDb::delete_channel(
    const std::string& channel_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    {
        Stmt q(db_, "SELECT 1 FROM channels WHERE id=?;");
        if (!q.s) return std::nullopt;
        q.bind_text(1, channel_id);
        if (q.step() != SQLITE_ROW) return std::nullopt;
    }

    // Deleting a category (v3): its synced channels would otherwise start
    // following whichever category ends up above them — a private
    // category's channels could turn public. Give them the category's
    // rows as their own first.
    std::vector<std::string> orphans;
    std::vector<DbOverwrite> category_rows;
    if (!layout_valid_) rebuild_channel_layout_unlocked_();
    for (const auto& [id, parent] : parent_of_) {
        if (parent == channel_id && overwrite_source_unlocked_(id) == channel_id) orphans.push_back(id);
    }
    if (!orphans.empty()) category_rows = overwrites_unlocked_(channel_id);

    WipeChannelResult out;
    // Collect child thread ids so their messages, attachments, members, and tags cascade cleanly.
    std::vector<std::string> child_threads;
    {
        Stmt q(db_, "SELECT id FROM threads WHERE parent_channel_id=?;");
        if (q.s) {
            q.bind_text(1, channel_id);
            while (q.step() == SQLITE_ROW) child_threads.push_back(q.col_text(0));
        }
    }
    // Collect blob paths before the rows go (mirrors wipe_channel), including child threads.
    auto collect_blobs = [&](const std::string& cid) {
        Stmt q(db_,
            "SELECT COALESCE(storage_path, '') FROM attachments "
            "WHERE channel_id=?;");
        if (!q.s) return false;
        q.bind_text(1, cid);
        while (q.step() == SQLITE_ROW) {
            std::string p = q.col_text(0);
            if (!p.empty()) out.unlink_paths.push_back(std::move(p));
        }
        return true;
    };
    if (!collect_blobs(channel_id)) return std::nullopt;
    for (const auto& tid : child_threads) collect_blobs(tid);

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;
    bool ok = true;
    for (const auto& child : orphans) {
        if (!ok) break;
        ok = write_own_overwrites(db_, child, category_rows, /*synced=*/false);
        overwrites_cache_.erase(child);
    }
    {
        // Key escrow goes with the channel.
        Stmt del(db_, "DELETE FROM channel_key_blobs WHERE channel_id=?;");
        if (del.s) { del.bind_text(1, channel_id); del.step(); }
    }
    {
        Stmt del(db_, "DELETE FROM channel_key_epochs WHERE channel_id=?;");
        if (del.s) { del.bind_text(1, channel_id); del.step(); }
    }
    for (const char* sql : {"DELETE FROM channel_key_refusals WHERE channel_id=?;",
                            "DELETE FROM channel_key_rotations WHERE channel_id=?;",
                            "DELETE FROM channel_read_cursors WHERE channel_id=?;"}) {
        Stmt del(db_, sql);
        if (del.s) { del.bind_text(1, channel_id); del.step(); }
    }
    for (const auto& tid : child_threads) {
        Stmt del(db_, "DELETE FROM channel_read_cursors WHERE channel_id=?;");
        if (del.s) { del.bind_text(1, tid); del.step(); }
    }
    {
        Stmt del(db_, "DELETE FROM attachments WHERE channel_id=?;");
        ok = del.s != nullptr;
        if (ok) {
            del.bind_text(1, channel_id);
            ok = del.step() == SQLITE_DONE;
            if (ok) out.deleted_attachment_count = sqlite3_changes(db_);
        }
    }
    if (ok) {
        Stmt del(db_, "DELETE FROM messages WHERE channel_id=?;");
        ok = del.s != nullptr;
        if (ok) {
            del.bind_text(1, channel_id);
            ok = del.step() == SQLITE_DONE;
            if (ok) out.deleted_message_count = sqlite3_changes(db_);
        }
    }
    if (ok) {
        for (const auto& tid : child_threads) {
            for (const char* sql : {
                    "DELETE FROM attachments WHERE channel_id=?;",
                    "DELETE FROM messages WHERE channel_id=?;",
                    "DELETE FROM thread_members WHERE thread_id=?;",
                    "DELETE FROM thread_tags WHERE thread_id=?;"}) {
                Stmt del(db_, sql);
                if (del.s) { del.bind_text(1, tid); del.step(); }
            }
        }
        for (const char* sql : {
                "DELETE FROM threads WHERE parent_channel_id=?;",
                "DELETE FROM forum_tags WHERE channel_id=?;"}) {
            Stmt del(db_, sql);
            if (del.s) { del.bind_text(1, channel_id); del.step(); }
        }
    }
    if (ok) {
        Stmt del(db_, "DELETE FROM channel_overwrites WHERE channel_id=?;");
        ok = del.s != nullptr;
        if (ok) {
            del.bind_text(1, channel_id);
            ok = del.step() == SQLITE_DONE;
        }
    }
    if (ok) {
        Stmt del(db_, "DELETE FROM channels WHERE id=?;");
        ok = del.s != nullptr;
        if (ok) {
            del.bind_text(1, channel_id);
            ok = del.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    overwrites_cache_.erase(channel_id);
    invalidate_channel_layout_();
    if (!ok) return std::nullopt;
    normalize_channel_order_();
    return out;
}

bool CommunityDb::set_nickname(int64_t uid, const std::string& raw_nickname) {
    const std::string nickname = clamp_utf8(raw_nickname, kMaxNicknameBytes);
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE members SET nickname=? WHERE uid=?;");
    if (!q.s) return false;
    q.bind_text(1, nickname);
    q.bind_int64(2, uid);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::set_channel_slowmode(const std::string& channel_id, int32_t seconds) {
    if (seconds < 0) seconds = 0;
    if (seconds > 21600) seconds = 21600;
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE channels SET slowmode_seconds=? WHERE id=? AND type IN (0, 3);");
    if (!q.s) return false;
    q.bind_int(1, seconds);
    q.bind_text(2, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::set_channel_topic(const std::string& channel_id, const std::string& topic) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE channels SET topic=? WHERE id=? AND type IN (0, 3);");
    if (!q.s) return false;
    q.bind_text(1, topic);
    q.bind_text(2, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}


bool CommunityDb::set_channel_voice_bitrate(const std::string& channel_id,
                                            int32_t kbps) {
    if (kbps < 0) kbps = 0;
    if (kbps > 512) kbps = 512;
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "UPDATE channels SET voice_bitrate_kbps=? WHERE id=? AND type=1;");
    if (!q.s) return false;
    q.bind_int(1, kbps);
    q.bind_text(2, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::set_channel_voice_user_limit(const std::string& channel_id,
                                               int32_t limit) {
    limit = std::clamp(limit, 0, 100);
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "UPDATE channels SET voice_user_limit=? WHERE id=? AND type=1;");
    if (!q.s) return false;
    q.bind_int(1, limit);
    q.bind_text(2, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::update_channel_retention(const std::string& channel_id,
                                           int32_t text_days,
                                           int32_t image_days,
                                           int32_t video_days,
                                           int32_t document_days,
                                           int32_t audio_days) {
    auto clamp = [](int32_t v) { return v < 0 ? 0 : v; };
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "UPDATE channels SET "
        "  retention_days_text=?, retention_days_image=?, retention_days_video=?, "
        "  retention_days_document=?, retention_days_audio=? "
        "WHERE id=?;");
    if (!q.s) return false;
    q.bind_int(1, clamp(text_days));
    q.bind_int(2, clamp(image_days));
    q.bind_int(3, clamp(video_days));
    q.bind_int(4, clamp(document_days));
    q.bind_int(5, clamp(audio_days));
    q.bind_text(6, channel_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

int64_t CommunityDb::insert_message(const std::string& channel_id,
                                    int64_t sender_uid,
                                    const std::string& sender,
                                    const std::string& content,
                                    int64_t timestamp,
                                    int64_t reply_to,
                                    const std::string& envelope,
                                    bool suppress_embeds) {
    std::lock_guard<std::mutex> lock(mutex_);
    // Only accept a reply_to that points at a real message in THIS channel;
    // otherwise store 0 (ignore a stale/cross-channel/forged reference).
    if (reply_to > 0) {
        Stmt chk(db_, "SELECT 1 FROM messages WHERE id=? AND channel_id=?;");
        bool ok = false;
        if (chk.s) {
            chk.bind_int64(1, reply_to);
            chk.bind_text(2, channel_id);
            ok = chk.step() == SQLITE_ROW;
        }
        if (!ok) reply_to = 0;
    }
    Stmt q(db_,
        "INSERT INTO messages(channel_id, sender, content, timestamp, reply_to, envelope, suppress_embeds, sender_uid) "
        "VALUES(?, ?, ?, ?, ?, ?, ?, ?);");
    if (!q.s) return 0;
    q.bind_text(1, channel_id);
    q.bind_text(2, sender);
    q.bind_text(3, content);
    q.bind_int64(4, timestamp);
    q.bind_int64(5, reply_to);
    q.bind_blob_or_null(6, envelope);
    q.bind_int(7, suppress_embeds ? 1 : 0);
    q.bind_int64(8, sender_uid);
    if (q.step() != SQLITE_DONE) return 0;
    return sqlite3_last_insert_rowid(db_);
}

namespace {
// Canonical message SELECT: the message columns plus the reply parent's
// sender/content via LEFT JOIN (COALESCEd to '' when not a reply or when the
// parent was deleted). Each sender comes as its uid, its current name (the
// member's; the sent-under name once they left) and the name it was sent
// under. Kept as one constant so every fetch path returns the same shape —
// read_message_row expects exactly this column order.
constexpr const char* kMessageSelect =
    "SELECT m.id, m.channel_id, m.sender_uid, COALESCE(sm.username, m.sender), m.sender, "
    "m.content, m.timestamp, m.edited_at, m.reply_to, "
    "COALESCE(p.sender_uid, 0), COALESCE(pm.username, p.sender, ''), COALESCE(p.sender, ''), "
    "COALESCE(p.content, ''), "
    // Parent's attachment kinds as "0,1,3" in position order ('' when none /
    // not a reply) — parsed by parse_kind_list below.
    "COALESCE((SELECT GROUP_CONCAT(kind, ',') FROM "
    "  (SELECT kind FROM attachments WHERE message_id = p.id ORDER BY position)), ''), "
    "m.envelope, p.envelope, m.suppress_embeds, "
    "COALESCE(th.id, ''), COALESCE(th.name, ''), COALESCE(th.message_count, 0), "
    "COALESCE(th.last_activity_at, 0), COALESCE(th.archived, 0), COALESCE(th.locked, 0) "
    "FROM messages m LEFT JOIN messages p "
    "ON p.id = m.reply_to AND p.channel_id = m.channel_id "
    "LEFT JOIN members sm ON sm.uid = m.sender_uid "
    "LEFT JOIN members pm ON pm.uid = p.sender_uid "
    "LEFT JOIN threads th "
    "ON (th.parent_message_id = m.id OR th.announce_message_id = m.id) "
    "AND th.parent_channel_id = m.channel_id ";

// "0,1,3" → {0,1,3}; "" → {}. Digits only, so a malformed token is skipped.
std::vector<int32_t> parse_kind_list(const std::string& s) {
    std::vector<int32_t> out;
    int32_t v = 0;
    bool any = false;
    for (char c : s) {
        if (c >= '0' && c <= '9') {
            v = v * 10 + (c - '0');
            any = true;
        } else if (c == ',') {
            if (any) out.push_back(v);
            v = 0;
            any = false;
        }
    }
    if (any) out.push_back(v);
    return out;
}

// Reads the columns of kMessageSelect (in order) into a DbMessage.
DbMessage read_message_row(Stmt& q) {
    DbMessage m;
    m.id = q.col_int64(0);
    m.channel_id = q.col_text(1);
    m.sender_uid = q.col_int64(2);
    m.sender = q.col_text(3);
    m.sent_sender = q.col_text(4);
    m.content = q.col_text(5);
    m.timestamp = q.col_int64(6);
    m.edited_at = q.col_int64(7);
    m.reply_to = q.col_int64(8);
    m.reply_to_sender_uid = q.col_int64(9);
    m.reply_to_sender = q.col_text(10);
    m.reply_to_sent_sender = q.col_text(11);
    m.reply_to_content = q.col_text(12);
    m.reply_to_attachment_kinds = parse_kind_list(q.col_text(13));
    m.envelope = q.col_blob(14);
    m.reply_to_envelope = q.col_blob(15);
    m.suppress_embeds = q.col_int(16) != 0;
    m.thread_id = q.col_text(17);
    m.thread_name = q.col_text(18);
    m.thread_message_count = q.col_int(19);
    m.thread_last_activity_at = q.col_int64(20);
    m.thread_archived = q.col_int(21) != 0;
    m.thread_locked = q.col_int(22) != 0;
    return m;
}
} // namespace

std::vector<DbMessage> CommunityDb::fetch_messages(const std::string& channel_id,
                                                   int64_t before_id,
                                                   int32_t limit,
                                                   bool* has_more,
                                                   int64_t viewer_uid) const {
    if (has_more) *has_more = false;
    // Cap limit server-side regardless of client input.
    if (limit <= 0) limit = 50;
    if (limit > 200) limit = 200;
    // Fetch one extra row so we can tell the caller whether more exist older
    // than the returned page without a second query.
    const int32_t fetch = limit + 1;

    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbMessage> out;
    const std::string sql =
        before_id > 0
            ? std::string(kMessageSelect) +
                  "WHERE m.channel_id=? AND m.id<? ORDER BY m.id DESC LIMIT ?;"
            : std::string(kMessageSelect) +
                  "WHERE m.channel_id=? ORDER BY m.id DESC LIMIT ?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    int next_idx = 2;
    if (before_id > 0) {
        q.bind_int64(next_idx++, before_id);
    }
    q.bind_int(next_idx, fetch);

    while (q.step() == SQLITE_ROW) out.push_back(read_message_row(q));

    if (static_cast<int32_t>(out.size()) > limit) {
        out.pop_back();
        if (has_more) *has_more = true;
    }
    hydrate_mentions_unlocked_(out);
    hydrate_reactions_unlocked_(out, viewer_uid);
    return out;
}

std::vector<DbMessage> CommunityDb::fetch_messages_around(const std::string& channel_id,
                                                         int64_t around_id,
                                                         int32_t limit,
                                                         bool* has_more_before,
                                                         bool* has_more_after,
                                                         int64_t viewer_uid) const {
    if (has_more_before) *has_more_before = false;
    if (has_more_after) *has_more_after = false;
    if (limit <= 0) limit = 25;
    if (limit > 100) limit = 100;
    std::lock_guard<std::mutex> lock(mutex_);

    // The target and older, newest-first; one extra to detect more older.
    std::vector<DbMessage> older;  // desc: around_id, then older
    {
        const std::string sql = std::string(kMessageSelect) +
            "WHERE m.channel_id=? AND m.id<=? ORDER BY m.id DESC LIMIT ?;";
        Stmt q(db_, sql.c_str());
        if (q.s) {
            q.bind_text(1, channel_id);
            q.bind_int64(2, around_id);
            q.bind_int(3, limit + 1);
            while (q.step() == SQLITE_ROW) older.push_back(read_message_row(q));
        }
    }
    if (static_cast<int32_t>(older.size()) > limit) {
        older.pop_back();
        if (has_more_before) *has_more_before = true;
    }

    // Strictly newer, oldest-first; one extra to detect more newer.
    std::vector<DbMessage> newer;  // asc
    {
        const std::string sql = std::string(kMessageSelect) +
            "WHERE m.channel_id=? AND m.id>? ORDER BY m.id ASC LIMIT ?;";
        Stmt q(db_, sql.c_str());
        if (q.s) {
            q.bind_text(1, channel_id);
            q.bind_int64(2, around_id);
            q.bind_int(3, limit + 1);
            while (q.step() == SQLITE_ROW) newer.push_back(read_message_row(q));
        }
    }
    if (static_cast<int32_t>(newer.size()) > limit) {
        newer.pop_back();
        if (has_more_after) *has_more_after = true;
    }

    // Combine oldest→newest: reverse(older) then newer.
    std::vector<DbMessage> out;
    out.reserve(older.size() + newer.size());
    out.assign(older.rbegin(), older.rend());
    for (auto& m : newer) out.push_back(std::move(m));
    hydrate_mentions_unlocked_(out);
    hydrate_reactions_unlocked_(out, viewer_uid);
    return out;
}

std::vector<DbMessage> CommunityDb::fetch_messages_after(const std::string& channel_id,
                                                        int64_t after_id,
                                                        int32_t limit,
                                                        bool* has_more_after,
                                                        int64_t viewer_uid) const {
    if (has_more_after) *has_more_after = false;
    if (limit <= 0) limit = 50;
    if (limit > 200) limit = 200;
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbMessage> out;  // asc = oldest→newest
    const std::string sql = std::string(kMessageSelect) +
        "WHERE m.channel_id=? AND m.id>? ORDER BY m.id ASC LIMIT ?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, after_id);
    q.bind_int(3, limit + 1);
    while (q.step() == SQLITE_ROW) out.push_back(read_message_row(q));
    if (static_cast<int32_t>(out.size()) > limit) {
        out.pop_back();
        if (has_more_after) *has_more_after = true;
    }
    hydrate_mentions_unlocked_(out);
    hydrate_reactions_unlocked_(out, viewer_uid);
    return out;
}

std::vector<DbMessage> CommunityDb::fetch_messages_by_ids(const std::vector<int64_t>& ids,
                                                          int64_t viewer_uid) const {
    std::vector<DbMessage> out;
    if (ids.empty()) return out;
    const size_t n = std::min<size_t>(ids.size(), 200);
    std::string placeholders;
    placeholders.reserve(n * 2);
    for (size_t i = 0; i < n; ++i) {
        if (i > 0) placeholders.push_back(',');
        placeholders.push_back('?');
    }
    const std::string sql = std::string(kMessageSelect) + "WHERE m.id IN (" + placeholders + ");";
    std::unordered_map<int64_t, DbMessage> by_id;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        Stmt q(db_, sql.c_str());
        if (!q.s) return out;
        for (size_t i = 0; i < n; ++i) q.bind_int64(static_cast<int>(i + 1), ids[i]);
        while (q.step() == SQLITE_ROW) {
            DbMessage m = read_message_row(q);
            by_id.emplace(m.id, std::move(m));
        }
        out.reserve(by_id.size());
        for (size_t i = 0; i < n; ++i) {
            auto it = by_id.find(ids[i]);
            if (it != by_id.end()) out.push_back(std::move(it->second));
        }
        hydrate_mentions_unlocked_(out);
        hydrate_reactions_unlocked_(out, viewer_uid);
    }
    return out;
}

std::vector<DbAttachment> CommunityDb::fetch_attachments_for_messages(
    const std::vector<int64_t>& message_ids) const {
    std::vector<DbAttachment> out;
    if (message_ids.empty()) return out;

    // Build `?,?,?` placeholder list sized to input. Bounded by fetch_messages
    // cap so this never explodes.
    std::string placeholders;
    placeholders.reserve(message_ids.size() * 2);
    for (size_t i = 0; i < message_ids.size(); ++i) {
        if (i > 0) placeholders.push_back(',');
        placeholders.push_back('?');
    }
    const std::string sql =
        "SELECT id, message_id, kind, filename, mime, size_bytes, "
        "  COALESCE(storage_path, ''), position, created_at, purged_at, "
        "  upload_status, expected_size, uploader_uid, width, height, "
        "  thumbnail_size_bytes, thumbnail_sizes_mask, duration_ms, "
        "  COALESCE(placeholder, ''), encrypted "
        "FROM attachments WHERE message_id IN (" + placeholders + ") "
        "  AND upload_status = 'ready' "
        "ORDER BY message_id ASC, position ASC;";

    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    for (size_t i = 0; i < message_ids.size(); ++i) {
        q.bind_int64(static_cast<int>(i + 1), message_ids[i]);
    }
    while (q.step() == SQLITE_ROW) {
        DbAttachment a;
        a.id = q.col_int64(0);
        a.message_id = q.col_int64(1);
        a.kind = q.col_int(2);
        a.filename = clamp_utf8(q.col_text(3), kMaxFilenameBytes);
        a.mime = safe_mime(q.col_text(4));
        a.size_bytes = q.col_int64(5);
        a.storage_path = q.col_text(6);
        a.position = q.col_int(7);
        a.created_at = q.col_int64(8);
        a.purged_at = q.col_int64(9);
        a.upload_status = q.col_text(10);
        a.expected_size = q.col_int64(11);
        a.uploader_uid = q.col_int64(12);
        a.width = q.col_int(13);
        a.height = q.col_int(14);
        a.thumbnail_size_bytes = q.col_int64(15);
        a.thumbnail_sizes_mask = q.col_int(16);
        a.duration_ms = q.col_int(17);
        a.placeholder = q.col_text(18);
        a.encrypted = q.col_int(19) != 0;
        out.push_back(std::move(a));
    }
    return out;
}

int64_t CommunityDb::insert_pending_attachment(const std::string& channel_id,
                                               int32_t kind,
                                               const std::string& filename,
                                               const std::string& mime,
                                               int64_t expected_size,
                                               const std::string& storage_path,
                                               int64_t uploader_uid,
                                               int32_t position,
                                               int32_t width,
                                               int32_t height,
                                               int32_t duration_ms,
                                               const std::string& placeholder,
                                               bool encrypted) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "INSERT INTO attachments("
        "  message_id, kind, filename, mime, size_bytes, storage_path, "
        "  position, created_at, purged_at, upload_status, expected_size, "
        "  uploader_uid, channel_id, width, height, duration_ms, placeholder, encrypted"
        ") VALUES(0, ?, ?, ?, 0, ?, ?, ?, 0, 'uploading', ?, ?, ?, ?, ?, ?, ?, ?);");
    if (!q.s) {
        std::cerr << "[DB] insert_pending_attachment prepare failed: "
                  << sqlite3_errmsg(db_) << "\n";
        return 0;
    }
    // Clamp dimensions defensively — we don't want client-supplied values
    // to end up negative, and absurdly large numbers are almost certainly
    // junk that shouldn't drive placeholder sizing.
    const int32_t w = width  < 0 ? 0 : (width  > 16384 ? 16384 : width);
    const int32_t h = height < 0 ? 0 : (height > 16384 ? 16384 : height);
    q.bind_int(1, kind);
    q.bind_text(2, filename);
    q.bind_text(3, mime);
    q.bind_text(4, storage_path);
    q.bind_int(5, position);
    q.bind_int64(6, now_seconds());
    q.bind_int64(7, expected_size);
    q.bind_int64(8, uploader_uid);
    q.bind_text(9, channel_id);
    q.bind_int(10, w);
    q.bind_int(11, h);
    // Clamp duration to non-negative; we don't cap an upper bound — even
    // a 24-hour audio attachment fits comfortably in int32 ms.
    q.bind_int(12, duration_ms < 0 ? 0 : duration_ms);
    // Opaque base64 blob. Length-capped so a malicious client can't use
    // it as unbounded storage — a real ThumbHash is ~34 base64 chars.
    q.bind_text(13, placeholder.size() > 128 ? std::string() : placeholder);
    q.bind_int(14, encrypted ? 1 : 0);
    int rc = q.step();
    if (rc != SQLITE_DONE) {
        std::cerr << "[DB] insert_pending_attachment step failed (rc=" << rc
                  << "): " << sqlite3_errmsg(db_) << "\n";
        return 0;
    }
    return sqlite3_last_insert_rowid(db_);
}

std::optional<DbAttachment> CommunityDb::get_attachment(int64_t attachment_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "SELECT id, message_id, kind, filename, mime, size_bytes, "
        "  COALESCE(storage_path, ''), position, created_at, purged_at, "
        "  upload_status, expected_size, uploader_uid, channel_id, width, height, "
        "  thumbnail_size_bytes, thumbnail_sizes_mask, duration_ms, "
        "  COALESCE(placeholder, ''), encrypted "
        "FROM attachments WHERE id=?;");
    if (!q.s) return std::nullopt;
    q.bind_int64(1, attachment_id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    DbAttachment a;
    a.id = q.col_int64(0);
    a.message_id = q.col_int64(1);
    a.kind = q.col_int(2);
    a.filename = clamp_utf8(q.col_text(3), kMaxFilenameBytes);
    a.mime = safe_mime(q.col_text(4));
    a.size_bytes = q.col_int64(5);
    a.storage_path = q.col_text(6);
    a.position = q.col_int(7);
    a.created_at = q.col_int64(8);
    a.purged_at = q.col_int64(9);
    a.upload_status = q.col_text(10);
    a.expected_size = q.col_int64(11);
    a.uploader_uid = q.col_int64(12);
    a.channel_id = q.col_text(13);
    a.width = q.col_int(14);
    a.height = q.col_int(15);
    a.thumbnail_size_bytes = q.col_int64(16);
    a.thumbnail_sizes_mask = q.col_int(17);
    a.duration_ms = q.col_int(18);
    a.placeholder = q.col_text(19);
    a.encrypted = q.col_int(20) != 0;
    return a;
}

bool CommunityDb::update_attachment_storage_path(int64_t attachment_id,
                                                  const std::string& path) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE attachments SET storage_path=? WHERE id=?;");
    if (!q.s) return false;
    q.bind_text(1, path);
    q.bind_int64(2, attachment_id);
    return q.step() == SQLITE_DONE && sqlite3_changes(db_) > 0;
}

bool CommunityDb::complete_attachment(int64_t attachment_id, int64_t final_size) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "UPDATE attachments SET upload_status='ready', size_bytes=? "
        "WHERE id=? AND upload_status='uploading';");
    if (!q.s) return false;
    q.bind_int64(1, final_size);
    q.bind_int64(2, attachment_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

std::optional<std::string> CommunityDb::abort_pending_attachment(int64_t attachment_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    std::string path;
    {
        Stmt q(db_,
            "SELECT COALESCE(storage_path, '') FROM attachments "
            "WHERE id=? AND upload_status='uploading';");
        if (!q.s) return std::nullopt;
        q.bind_int64(1, attachment_id);
        if (q.step() != SQLITE_ROW) return std::nullopt;
        path = q.col_text(0);
    }
    Stmt del(db_, "DELETE FROM attachments WHERE id=? AND upload_status='uploading';");
    if (!del.s) return std::nullopt;
    del.bind_int64(1, attachment_id);
    if (del.step() != SQLITE_DONE) return std::nullopt;
    if (sqlite3_changes(db_) == 0) return std::nullopt;
    return path;
}

bool CommunityDb::set_attachment_thumbnail_size(int64_t attachment_id, int64_t size) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE attachments SET thumbnail_size_bytes=? WHERE id=?;");
    if (!q.s) return false;
    q.bind_int64(1, size < 0 ? 0 : size);
    q.bind_int64(2, attachment_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

bool CommunityDb::add_attachment_thumbnail_size(int64_t attachment_id,
                                                int32_t size_bit,
                                                int64_t bytes) {
    if (size_bit == 0 || bytes < 0) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    // OR the bit and accumulate bytes. Re-uploads of the same size add
    // their new byte count again — the total drifts slightly upward but
    // it's only used as a presence/sizing hint, not for billing.
    Stmt q(db_,
        "UPDATE attachments "
        "SET thumbnail_size_bytes = thumbnail_size_bytes + ?, "
        "    thumbnail_sizes_mask = thumbnail_sizes_mask | ? "
        "WHERE id=?;");
    if (!q.s) return false;
    q.bind_int64(1, bytes);
    q.bind_int(2, size_bit);
    q.bind_int64(3, attachment_id);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

std::vector<int64_t> CommunityDb::bind_attachments(const std::vector<int64_t>& attachment_ids,
                                                    int64_t message_id,
                                                    const std::string& channel_id,
                                                    int64_t uploader_uid,
                                                    bool require_encrypted) {
    std::vector<int64_t> bound;
    if (attachment_ids.empty()) return bound;

    std::string placeholders;
    for (size_t i = 0; i < attachment_ids.size(); ++i) {
        if (i > 0) placeholders.push_back(',');
        placeholders.push_back('?');
    }

    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return {};   // DB1
    // Collect the ids that are actually eligible for binding. A UPDATE ...
    // RETURNING would do this in one shot but we stay portable to older SQLite.
    {
        const std::string select_sql =
            "SELECT id FROM attachments "
            "WHERE id IN (" + placeholders + ") "
            "  AND upload_status='ready' "
            "  AND message_id=0 "
            "  AND uploader_uid=? "
            "  AND channel_id=? "
            "  AND encrypted=?;";
        Stmt q(db_, select_sql.c_str());
        if (!q.s) { exec_sql(db_, "ROLLBACK;"); return bound; }
        for (size_t i = 0; i < attachment_ids.size(); ++i) {
            q.bind_int64(static_cast<int>(i + 1), attachment_ids[i]);
        }
        q.bind_int64(static_cast<int>(attachment_ids.size() + 1), uploader_uid);
        q.bind_text(static_cast<int>(attachment_ids.size() + 2), channel_id);
        q.bind_int(static_cast<int>(attachment_ids.size() + 3), require_encrypted ? 1 : 0);
        while (q.step() == SQLITE_ROW) {
            bound.push_back(q.col_int64(0));
        }
    }
    if (bound.empty()) { exec_sql(db_, "ROLLBACK;"); return bound; }

    // Bind them with a single UPDATE — guaranteed to match the eligibility
    // check since we're inside the transaction.
    std::string bind_placeholders;
    for (size_t i = 0; i < bound.size(); ++i) {
        if (i > 0) bind_placeholders.push_back(',');
        bind_placeholders.push_back('?');
    }
    const std::string update_sql =
        "UPDATE attachments SET message_id=? "
        "WHERE id IN (" + bind_placeholders + ");";
    Stmt upd(db_, update_sql.c_str());
    if (!upd.s) { exec_sql(db_, "ROLLBACK;"); bound.clear(); return bound; }
    upd.bind_int64(1, message_id);
    for (size_t i = 0; i < bound.size(); ++i) {
        upd.bind_int64(static_cast<int>(i + 2), bound[i]);
    }
    if (upd.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); bound.clear(); return bound; }

    // Re-number positions in binding order so the client sees them in the
    // order the uploader committed them, regardless of upload completion order.
    for (size_t i = 0; i < bound.size(); ++i) {
        Stmt pos(db_, "UPDATE attachments SET position=? WHERE id=?;");
        if (!pos.s) continue;
        pos.bind_int(1, static_cast<int>(i));
        pos.bind_int64(2, bound[i]);
        pos.step();
    }

    exec_sql(db_, "COMMIT;");
    return bound;
}

std::vector<DbAttachment> CommunityDb::list_stale_pending_attachments(
    int64_t uploading_cutoff_ts, int64_t ready_cutoff_ts) const {
    std::vector<DbAttachment> out;
    std::lock_guard<std::mutex> lock(mutex_);
    // Anything not 'uploading' gets the longer ready-cutoff — a finished
    // upload waiting in a compose box must not vanish after an hour.
    Stmt q(db_,
        "SELECT id, message_id, kind, filename, mime, size_bytes, "
        "  COALESCE(storage_path, ''), position, created_at, purged_at, "
        "  upload_status, expected_size, uploader_uid, channel_id "
        "FROM attachments WHERE message_id=0 "
        "  AND ((upload_status='uploading' AND MAX(created_at, last_activity_at)<?) "
        "    OR (upload_status<>'uploading' AND created_at<?));");
    if (!q.s) return out;
    q.bind_int64(1, uploading_cutoff_ts);
    q.bind_int64(2, ready_cutoff_ts);
    while (q.step() == SQLITE_ROW) {
        DbAttachment a;
        a.id = q.col_int64(0);
        a.message_id = q.col_int64(1);
        a.kind = q.col_int(2);
        a.filename = clamp_utf8(q.col_text(3), kMaxFilenameBytes);
        a.mime = safe_mime(q.col_text(4));
        a.size_bytes = q.col_int64(5);
        a.storage_path = q.col_text(6);
        a.position = q.col_int(7);
        a.created_at = q.col_int64(8);
        a.purged_at = q.col_int64(9);
        a.upload_status = q.col_text(10);
        a.expected_size = q.col_int64(11);
        a.uploader_uid = q.col_int64(12);
        out.push_back(std::move(a));
    }
    return out;
}

bool CommunityDb::delete_attachment_row(int64_t attachment_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM attachments WHERE id=?;");
    if (!q.s) return false;
    q.bind_int64(1, attachment_id);
    return q.step() == SQLITE_DONE && sqlite3_changes(db_) > 0;
}

void CommunityDb::touch_attachment_activity(int64_t attachment_id, int64_t ts) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE attachments SET last_activity_at=? WHERE id=?;");
    if (!q.s) return;
    q.bind_int64(1, ts);
    q.bind_int64(2, attachment_id);
    q.step();
}

CommunityDb::WipeChannelResult CommunityDb::wipe_channel(const std::string& channel_id) {
    WipeChannelResult out;
    std::lock_guard<std::mutex> lock(mutex_);

    // Pull every storage_path the channel owns BEFORE we delete the
    // rows — once they're gone we can't reconstruct the disk paths.
    // Includes ready, uploading, and tombstoned rows; harmless to call
    // remove() on a path that's already missing.
    {
        Stmt q(db_,
            "SELECT COALESCE(storage_path, '') FROM attachments "
            "WHERE channel_id=?;");
        if (!q.s) return out;
        q.bind_text(1, channel_id);
        while (q.step() == SQLITE_ROW) {
            std::string p = q.col_text(0);
            if (!p.empty()) out.unlink_paths.push_back(std::move(p));
        }
    }

    // Wrap the destructive bit in a transaction so a failure mid-way
    // doesn't leave us with messages without their attachments (or vice
    // versa).
    if (!exec_sql(db_, "BEGIN;")) return out;

    auto rollback_and_return = [&](WipeChannelResult& r) -> WipeChannelResult& {
        exec_sql(db_, "ROLLBACK;");
        r.deleted_message_count = 0;
        r.deleted_attachment_count = 0;
        r.unlink_paths.clear();
        return r;
    };

    {
        Stmt del(db_, "DELETE FROM attachments WHERE channel_id=?;");
        if (!del.s) return rollback_and_return(out);
        del.bind_text(1, channel_id);
        if (del.step() != SQLITE_DONE) return rollback_and_return(out);
        out.deleted_attachment_count = sqlite3_changes(db_);
    }
    {
        Stmt del(db_, "DELETE FROM message_reactions WHERE channel_id=?;");
        if (!del.s) return rollback_and_return(out);
        del.bind_text(1, channel_id);
        if (del.step() != SQLITE_DONE) return rollback_and_return(out);
    }
    {
        Stmt del(db_, "DELETE FROM messages WHERE channel_id=?;");
        if (!del.s) return rollback_and_return(out);
        del.bind_text(1, channel_id);
        if (del.step() != SQLITE_DONE) return rollback_and_return(out);
        out.deleted_message_count = sqlite3_changes(db_);
    }

    if (!exec_sql(db_, "COMMIT;")) return rollback_and_return(out);
    return out;
}

// --- Per-message delete (see docs/superpowers/specs/
//     2026-05-15-message-deletion-design.md) ---

std::optional<CommunityDb::MessageSender> CommunityDb::get_message_sender(
    const std::string& channel_id, int64_t message_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT sender_uid, sender FROM messages WHERE id=? AND channel_id=?;");
    if (!q.s) return std::nullopt;
    q.bind_int64(1, message_id);
    q.bind_text(2, channel_id);
    if (q.step() == SQLITE_ROW) {
        return MessageSender{q.col_int64(0), q.col_text(1)};
    }
    return std::nullopt;
}

std::optional<CommunityDb::MessagePreview> CommunityDb::get_message_preview(
    const std::string& channel_id, int64_t message_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    MessagePreview out;
    {
        Stmt q(db_,
            "SELECT m.sender_uid, COALESCE(sm.username, m.sender), m.sender, m.content, m.envelope "
            "FROM messages m LEFT JOIN members sm ON sm.uid = m.sender_uid "
            "WHERE m.id=? AND m.channel_id=?;");
        if (!q.s) return std::nullopt;
        q.bind_int64(1, message_id);
        q.bind_text(2, channel_id);
        if (q.step() != SQLITE_ROW) return std::nullopt;
        out.sender_uid = q.col_int64(0);
        out.sender = q.col_text(1);
        out.sent_sender = q.col_text(2);
        out.content = q.col_text(3);
        out.envelope = q.col_blob(4);
    }
    Stmt a(db_, "SELECT kind FROM attachments WHERE message_id=? ORDER BY position;");
    if (a.s) {
        a.bind_int64(1, message_id);
        while (a.step() == SQLITE_ROW) {
            out.attachment_kinds.push_back(static_cast<int32_t>(a.col_int64(0)));
        }
    }
    return out;
}

bool CommunityDb::edit_message(const std::string& channel_id, int64_t message_id,
                               int64_t editor_uid,
                               const std::string& content,
                               int64_t edited_at, const std::string& envelope,
                               bool suppress_embeds) {
    std::lock_guard<std::mutex> lock(mutex_);
    // Ownership is enforced in the WHERE: the row updates only if it exists in
    // this channel AND was sent by the editor's account. changes()==0 → not
    // found or not the owner (indistinguishable to the caller, which is
    // fine). The envelope column is always rewritten (NULL for a plaintext
    // edit).
    Stmt q(db_,
        "UPDATE messages SET content=?, edited_at=?, envelope=?, suppress_embeds=? "
        "WHERE id=? AND channel_id=? AND sender_uid=?;");
    if (!q.s) return false;
    q.bind_text(1, content);
    q.bind_int64(2, edited_at);
    q.bind_blob_or_null(3, envelope);
    q.bind_int(4, suppress_embeds ? 1 : 0);
    q.bind_int64(5, message_id);
    q.bind_text(6, channel_id);
    q.bind_int64(7, editor_uid);
    if (q.step() != SQLITE_DONE) return false;
    return sqlite3_changes(db_) > 0;
}

// ─── Encrypted text channels: key escrow ─────────────────────────────────

uint32_t CommunityDb::channel_key_current_epoch(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT COALESCE(MAX(epoch), 0) FROM channel_key_epochs WHERE channel_id=?;");
    if (!q.s) return 0;
    q.bind_text(1, channel_id);
    if (q.step() != SQLITE_ROW) return 0;
    return static_cast<uint32_t>(q.col_int64(0));
}

int CommunityDb::channel_key_publish(const std::string& channel_id, uint32_t epoch, bool create,
                                     int64_t sender_uid, const std::string& sender,
                                     const std::string& key_check,
                                     const std::vector<KeyBlobIn>& blobs,
                                     int64_t now) {
    std::lock_guard<std::mutex> lock(mutex_);
    // One transaction: an epoch never exists without the blobs it was
    // created with, and 500 blobs cost one commit, not 500.
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return -1;   // DB1
    bool ok = true;
    uint32_t current = 0;
    {
        Stmt q(db_, "SELECT COALESCE(MAX(epoch), 0) FROM channel_key_epochs WHERE channel_id=?;");
        ok = q.s != nullptr;
        if (ok) {
            q.bind_text(1, channel_id);
            if (q.step() == SQLITE_ROW) current = static_cast<uint32_t>(q.col_int64(0));
        }
    }
    if (ok) ok = create ? epoch == current + 1 : (epoch >= 1 && epoch <= current);
    if (ok && create) {
        Stmt ins(db_,
            "INSERT INTO channel_key_epochs(channel_id, epoch, created_by_uid, created_by, created_at, key_check) "
            "VALUES(?1, ?2, ?3, COALESCE((SELECT username FROM members WHERE uid = ?3), ''), ?4, ?5);");
        ok = ins.s != nullptr;
        if (ok) {
            ins.bind_text(1, channel_id);
            ins.bind_int64(2, epoch);
            ins.bind_int64(3, sender_uid);
            ins.bind_int64(4, now);
            ins.bind_blob_or_null(5, key_check);
            ok = ins.step() == SQLITE_DONE;
        }
    }
    int landed = 0;
    for (size_t i = 0; ok && i < blobs.size(); ++i) {
        const auto& b = blobs[i];
        Stmt q(db_,
            "INSERT OR IGNORE INTO channel_key_blobs"
            "(channel_id, epoch, recipient_uid, recipient, sender_uid, sender, blob, created_at) "
            "VALUES(?, ?, ?, ?, ?, ?, ?, ?);");
        ok = q.s != nullptr;
        if (!ok) break;
        q.bind_text(1, channel_id);
        q.bind_int64(2, epoch);
        q.bind_int64(3, b.recipient_uid);
        q.bind_text(4, b.recipient);
        q.bind_int64(5, sender_uid);
        q.bind_text(6, sender);
        q.bind_blob_or_null(7, b.blob);
        q.bind_int64(8, now);
        ok = q.step() == SQLITE_DONE;
        if (ok && sqlite3_changes(db_) > 0) ++landed;
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok ? landed : -1;
}

bool CommunityDb::channel_key_holds(const std::string& channel_id, uint32_t epoch, int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT 1 FROM channel_key_blobs WHERE channel_id=? AND epoch=? AND recipient_uid=?;");
    if (!q.s) return false;
    q.bind_text(1, channel_id);
    q.bind_int64(2, epoch);
    q.bind_int64(3, uid);
    return q.step() == SQLITE_ROW;
}

bool CommunityDb::channel_key_has_holder(const std::string& channel_id, uint32_t epoch) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT 1 FROM channel_key_blobs WHERE channel_id=? AND epoch=? LIMIT 1;");
    if (!q.s) return false;
    q.bind_text(1, channel_id);
    q.bind_int64(2, epoch);
    return q.step() == SQLITE_ROW;
}

std::vector<DbChannelKeyBlob> CommunityDb::channel_key_blobs_for(const std::string& channel_id,
                                                                 int64_t recipient_uid,
                                                                 uint32_t after_epoch, size_t limit) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbChannelKeyBlob> out;
    Stmt q(db_,
        "SELECT b.epoch, b.sender_uid, b.sender, b.recipient, b.blob, e.key_check "
        "FROM channel_key_blobs b "
        "LEFT JOIN channel_key_epochs e ON e.channel_id = b.channel_id AND e.epoch = b.epoch "
        "WHERE b.channel_id=? AND b.recipient_uid=? AND b.epoch > ? ORDER BY b.epoch LIMIT ?;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, recipient_uid);
    q.bind_int64(3, after_epoch);
    q.bind_int64(4, static_cast<int64_t>(limit));
    while (q.step() == SQLITE_ROW) {
        DbChannelKeyBlob b;
        b.epoch = static_cast<uint32_t>(q.col_int64(0));
        b.sender_uid = q.col_int64(1);
        // Names are bounded as read: a recipient name stored before the
        // publish check (review A1) could outgrow a whole page. A blob
        // whose name had to be cut won't open, and its recipient drops it.
        b.sender = utf8_prefix(q.col_text(2), kMaxUsernameBytes);
        b.recipient_uid = recipient_uid;
        b.recipient = utf8_prefix(q.col_text(3), kMaxUsernameBytes);
        b.blob = q.col_blob(4);
        b.key_check = q.col_blob(5);
        out.push_back(std::move(b));
    }
    return out;
}

std::unordered_map<int64_t, uint32_t> CommunityDb::channel_key_held_counts(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_map<int64_t, uint32_t> out;
    Stmt q(db_,
        "SELECT recipient_uid, COUNT(*) FROM channel_key_blobs WHERE channel_id=? GROUP BY recipient_uid;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    while (q.step() == SQLITE_ROW) out[q.col_int64(0)] = static_cast<uint32_t>(q.col_int64(1));
    return out;
}

std::vector<uint32_t> CommunityDb::channel_key_missing_epochs(const std::string& channel_id,
                                                              int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<uint32_t> out;
    Stmt q(db_,
        "SELECT e.epoch FROM channel_key_epochs e "
        "WHERE e.channel_id=? AND NOT EXISTS ("
        "  SELECT 1 FROM channel_key_blobs b "
        "  WHERE b.channel_id=e.channel_id AND b.epoch=e.epoch AND b.recipient_uid=?) "
        "ORDER BY e.epoch;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, uid);
    while (q.step() == SQLITE_ROW) out.push_back(static_cast<uint32_t>(q.col_int64(0)));
    return out;
}

std::unordered_map<int64_t, std::vector<uint32_t>> CommunityDb::channel_key_missing_epochs_for(
        const std::string& channel_id, const std::vector<int64_t>& uids, size_t per_uid) const {
    std::unordered_map<int64_t, std::vector<uint32_t>> out;
    if (uids.empty()) return out;
    // The uids go in as one JSON array, so the statement text (and its
    // cache entry) is the same for every page.
    std::string list = "[";
    for (size_t i = 0; i < uids.size(); ++i) {
        if (i) list += ',';
        list += std::to_string(uids[i]);
    }
    list += ']';
    std::lock_guard<std::mutex> lock(mutex_);
    // Every (uid, epoch) pair without a blob: an anti-join on the blobs'
    // primary key.
    Stmt q(db_,
        "WITH u(uid) AS (SELECT value FROM json_each(?2)) "
        "SELECT u.uid, e.epoch FROM u JOIN channel_key_epochs e ON e.channel_id = ?1 "
        "WHERE NOT EXISTS (SELECT 1 FROM channel_key_blobs b "
        "  WHERE b.channel_id = ?1 AND b.epoch = e.epoch AND b.recipient_uid = u.uid) "
        "ORDER BY u.uid, e.epoch;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_text(2, list);
    while (q.step() == SQLITE_ROW) {
        auto& epochs = out[q.col_int64(0)];
        if (epochs.size() < per_uid) epochs.push_back(static_cast<uint32_t>(q.col_int64(1)));
    }
    return out;
}

std::vector<int64_t> CommunityDb::channel_key_holders(const std::string& channel_id, uint32_t epoch) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<int64_t> out;
    Stmt q(db_,
        "SELECT recipient_uid FROM channel_key_blobs WHERE channel_id=? AND epoch=? ORDER BY recipient_uid;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, epoch);
    while (q.step() == SQLITE_ROW) out.push_back(q.col_int64(0));
    return out;
}

int CommunityDb::channel_key_reject(const std::string& channel_id, int64_t recipient_uid,
                                    const std::vector<uint32_t>& epochs, bool bad, int64_t now) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return -1;   // DB1
    bool ok = true;
    int deleted = 0;
    for (size_t i = 0; ok && i < epochs.size(); ++i) {
        int64_t sender_uid = 0;
        {
            Stmt q(db_, "SELECT sender_uid FROM channel_key_blobs WHERE channel_id=? AND epoch=? AND recipient_uid=?;");
            ok = q.s != nullptr;
            if (!ok) break;
            q.bind_text(1, channel_id);
            q.bind_int64(2, epochs[i]);
            q.bind_int64(3, recipient_uid);
            if (q.step() != SQLITE_ROW) continue;   // nothing of theirs there
            sender_uid = q.col_int64(0);
        }
        {
            Stmt del(db_, "DELETE FROM channel_key_blobs WHERE channel_id=? AND epoch=? AND recipient_uid=?;");
            ok = del.s != nullptr;
            if (!ok) break;
            del.bind_text(1, channel_id);
            del.bind_int64(2, epochs[i]);
            del.bind_int64(3, recipient_uid);
            ok = del.step() == SQLITE_DONE;
            if (ok) deleted += sqlite3_changes(db_);
        }
        if (ok && bad && sender_uid != recipient_uid && sender_uid != 0) {
            Stmt ins(db_,
                "INSERT OR IGNORE INTO channel_key_refusals(channel_id, recipient_uid, sender_uid, created_at) "
                "VALUES(?, ?, ?, ?);");
            ok = ins.s != nullptr;
            if (!ok) break;
            ins.bind_text(1, channel_id);
            ins.bind_int64(2, recipient_uid);
            ins.bind_int64(3, sender_uid);
            ins.bind_int64(4, now);
            ok = ins.step() == SQLITE_DONE;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok ? deleted : -1;
}

std::unordered_set<int64_t> CommunityDb::channel_key_refused_senders(const std::string& channel_id,
                                                                     int64_t recipient_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_set<int64_t> out;
    Stmt q(db_, "SELECT sender_uid FROM channel_key_refusals WHERE channel_id=? AND recipient_uid=?;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, recipient_uid);
    while (q.step() == SQLITE_ROW) out.insert(q.col_int64(0));
    return out;
}

std::unordered_set<int64_t> CommunityDb::channel_key_refusing_recipients(const std::string& channel_id,
                                                                         int64_t sender_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_set<int64_t> out;
    Stmt q(db_, "SELECT recipient_uid FROM channel_key_refusals WHERE channel_id=? AND sender_uid=?;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    q.bind_int64(2, sender_uid);
    while (q.step() == SQLITE_ROW) out.insert(q.col_int64(0));
    return out;
}

bool CommunityDb::channel_key_unrefused_holder_exists(const std::string& channel_id, uint32_t epoch,
                                                      int64_t recipient_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "SELECT 1 FROM channel_key_blobs b "
        "WHERE b.channel_id=?1 AND b.epoch=?2 AND b.recipient_uid<>?3 AND NOT EXISTS ("
        "  SELECT 1 FROM channel_key_refusals r "
        "  WHERE r.channel_id=?1 AND r.recipient_uid=?3 AND r.sender_uid=b.recipient_uid) "
        "LIMIT 1;");
    if (!q.s) return false;
    q.bind_text(1, channel_id);
    q.bind_int64(2, epoch);
    q.bind_int64(3, recipient_uid);
    return q.step() == SQLITE_ROW;
}

void CommunityDb::channel_key_rotation_set(const std::string& channel_id, int64_t now) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "INSERT OR IGNORE INTO channel_key_rotations(channel_id, due_since) VALUES(?, ?);");
    if (!q.s) return;
    q.bind_text(1, channel_id);
    q.bind_int64(2, now);
    q.step();
}

bool CommunityDb::channel_key_rotation_due(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT 1 FROM channel_key_rotations WHERE channel_id=?;");
    if (!q.s) return false;
    q.bind_text(1, channel_id);
    return q.step() == SQLITE_ROW;
}

void CommunityDb::channel_key_rotation_clear(const std::string& channel_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM channel_key_rotations WHERE channel_id=?;");
    if (!q.s) return;
    q.bind_text(1, channel_id);
    q.step();
}

std::unordered_set<std::string> CommunityDb::channel_key_rotations_due() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_set<std::string> out;
    Stmt q(db_, "SELECT channel_id FROM channel_key_rotations;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out.insert(q.col_text(0));
    return out;
}

void CommunityDb::channel_key_delete_recipient(int64_t recipient_uid) {
    std::lock_guard<std::mutex> lock(mutex_);
    for (const char* sql : {"DELETE FROM channel_key_blobs WHERE recipient_uid=?;",
                            "DELETE FROM channel_key_refusals WHERE recipient_uid=?;"}) {
        Stmt q(db_, sql);
        if (!q.s) continue;
        q.bind_int64(1, recipient_uid);
        q.step();
    }
}

std::vector<std::string> CommunityDb::channel_key_channels_with_epochs() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::string> out;
    Stmt q(db_, "SELECT DISTINCT channel_id FROM channel_key_epochs;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) out.push_back(q.col_text(0));
    return out;
}

CommunityDb::DeleteMessageResult CommunityDb::delete_message(
    const std::string& channel_id, int64_t message_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    DeleteMessageResult result;

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return result;

    auto rollback = [&]() {
        exec_sql(db_, "ROLLBACK;");
        result.unlink_paths.clear();
        result.ok = false;
    };

    // Collect storage_paths of bound attachments before deletion.
    // Only rows with a non-empty storage_path get an unlink — 'uploading'
    // rows with placeholder paths and tombstoned rows where storage_path
    // is empty are skipped (they have no on-disk blob to remove).
    {
        Stmt q(db_,
            "SELECT COALESCE(storage_path, '') FROM attachments "
            "WHERE message_id=?;");
        if (!q.s) { rollback(); return result; }
        q.bind_int64(1, message_id);
        while (q.step() == SQLITE_ROW) {
            std::string p = q.col_text(0);
            if (!p.empty()) result.unlink_paths.push_back(std::move(p));
        }
    }

    // Delete attachment rows.
    {
        Stmt q(db_, "DELETE FROM attachments WHERE message_id=?;");
        if (!q.s) { rollback(); return result; }
        q.bind_int64(1, message_id);
        if (q.step() != SQLITE_DONE) { rollback(); return result; }
    }

    // Delete the message row.
    bool deleted = false;
    {
        Stmt q(db_, "DELETE FROM messages WHERE id=? AND channel_id=?;");
        if (!q.s) { rollback(); return result; }
        q.bind_int64(1, message_id);
        q.bind_text(2, channel_id);
        deleted = (q.step() == SQLITE_DONE) && sqlite3_changes(db_) == 1;
    }

    if (deleted) {
        if (!exec_sql(db_, "COMMIT;")) { rollback(); return result; }
        result.ok = true;
    } else {
        rollback();
    }
    return result;
}

bool CommunityDb::can_delete_others(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    return (effective_permissions_unlocked_(uid) & perms::kManageMessages) != 0;
}

CommunityDb::PurgedMessages CommunityDb::delete_messages_by_sender_since(
    int64_t sender_uid, int64_t since_ts) {
    PurgedMessages out;
    if (sender_uid == 0) return out;
    std::lock_guard<std::mutex> lock(mutex_);
    // The account's rows by uid: a rename inside the window can't shield them.
    const std::string who = "sender_uid=?";
    auto bind_who = [&](Stmt& q) {
        q.bind_int64(1, sender_uid);
        q.bind_int64(2, since_ts);
    };
    {
        Stmt q(db_, ("SELECT id, channel_id FROM messages WHERE " + who + " AND timestamp>=?;").c_str());
        if (!q.s) return out;
        bind_who(q);
        while (q.step() == SQLITE_ROW) {
            out.messages.emplace_back(q.col_text(1), q.col_int64(0));
        }
    }
    if (out.messages.empty()) return out;
    {
        Stmt q(db_, ("SELECT storage_path FROM attachments "
                     "WHERE storage_path IS NOT NULL AND storage_path != '' AND message_id IN "
                     "  (SELECT id FROM messages WHERE " + who + " AND timestamp>=?);").c_str());
        if (q.s) {
            bind_who(q);
            while (q.step() == SQLITE_ROW) out.unlink_paths.push_back(q.col_text(0));
        }
    }
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return {};   // DB1
    {
        Stmt q(db_, ("DELETE FROM attachments WHERE message_id IN "
                     "  (SELECT id FROM messages WHERE " + who + " AND timestamp>=?);").c_str());
        if (q.s) { bind_who(q); q.step(); }
    }
    {
        Stmt q(db_, ("DELETE FROM messages WHERE " + who + " AND timestamp>=?;").c_str());
        if (q.s) { bind_who(q); q.step(); }
    }
    exec_sql(db_, "COMMIT;");
    return out;
}

StorageUsage CommunityDb::storage_usage(int max_channels, int max_largest) const {
    StorageUsage out;
    std::lock_guard<std::mutex> lock(mutex_);
    {
        Stmt q(db_,
            "SELECT COALESCE(SUM(size_bytes),0), COALESCE(SUM(thumbnail_size_bytes),0), COUNT(*) "
            "FROM attachments WHERE purged_at=0;");
        if (q.s && q.step() == SQLITE_ROW) {
            out.attachments_bytes = q.col_int64(0);
            out.thumbnails_bytes  = q.col_int64(1);
            out.attachment_count  = q.col_int64(2);
        }
    }
    {
        Stmt q(db_,
            "SELECT COALESCE(SUM(size_bytes),0), COUNT(*) FROM soundboard_sounds;");
        if (q.s && q.step() == SQLITE_ROW) {
            out.soundboard_bytes = q.col_int64(0);
            out.soundboard_count = q.col_int64(1);
        }
    }
    {
        Stmt q(db_,
            "SELECT COALESCE(SUM(size_bytes),0), COUNT(*) FROM clips WHERE upload_status='ready';");
        if (q.s && q.step() == SQLITE_ROW) {
            out.clips_bytes = q.col_int64(0);
            out.clips_count = q.col_int64(1);
        }
    }
    {
        Stmt q(db_,
            "SELECT kind, COALESCE(SUM(size_bytes),0), COUNT(*) "
            "FROM attachments WHERE purged_at=0 GROUP BY kind;");
        if (q.s) {
            while (q.step() == SQLITE_ROW) {
                out.by_kind.push_back({ q.col_int(0), q.col_int64(1), q.col_int64(2) });
            }
        }
    }
    if (max_channels > 0) {
        Stmt q(db_,
            "SELECT channel_id, COALESCE(SUM(size_bytes),0) AS b, COUNT(*) "
            "FROM attachments WHERE purged_at=0 GROUP BY channel_id "
            "ORDER BY b DESC LIMIT ?;");
        if (q.s) {
            q.bind_int(1, max_channels);
            while (q.step() == SQLITE_ROW) {
                StorageUsage::Channel c;
                c.channel_id = q.col_text(0);
                c.bytes = q.col_int64(1);
                c.count = q.col_int64(2);
                out.by_channel.push_back(std::move(c));
            }
        }
    }
    if (max_largest > 0) {
        Stmt q(db_,
            "SELECT id, filename, size_bytes, channel_id, kind "
            "FROM attachments WHERE purged_at=0 ORDER BY size_bytes DESC LIMIT ?;");
        if (q.s) {
            q.bind_int(1, max_largest);
            while (q.step() == SQLITE_ROW) {
                StorageUsage::Largest l;
                l.id = q.col_int64(0);
                l.filename = clamp_utf8(q.col_text(1), kMaxFilenameBytes);
                l.size_bytes = q.col_int64(2);
                l.channel_id = q.col_text(3);
                l.kind = q.col_int(4);
                out.largest.push_back(std::move(l));
            }
        }
    }
    return out;
}

int64_t CommunityDb::min_free_bytes() const {
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string v = get_meta_("min_free_bytes");
    if (v.empty()) return kDefaultMinFreeBytes;
    try { return std::max<int64_t>(0, std::stoll(v)); }
    catch (...) { return kDefaultMinFreeBytes; }
}

int64_t CommunityDb::set_min_free_bytes(int64_t bytes) {
    if (bytes < 0) bytes = 0;
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("min_free_bytes", std::to_string(bytes));
    return bytes;
}

void CommunityDb::add_audit(int64_t actor_uid, const std::string& actor, const std::string& action,
                            int64_t target_uid, const std::string& target,
                            const std::string& channel_id, const std::string& details) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "INSERT INTO audit_log(ts, actor_uid, actor, action, target_uid, target, channel_id, details) "
        "VALUES(?, ?, ?, ?, ?, ?, ?, ?);");
    if (!q.s) return;
    q.bind_int64(1, now_seconds());
    q.bind_int64(2, actor_uid);
    q.bind_text(3, actor);
    q.bind_text(4, action);
    q.bind_int64(5, target_uid);
    q.bind_text(6, clamp_utf8(target, kMaxAuditTargetBytes));
    q.bind_text(7, channel_id);
    q.bind_text(8, clamp_utf8(details, kMaxAuditDetailsBytes));
    q.step();
}

std::vector<DbAuditEntry> CommunityDb::list_audit(int64_t before_id, int32_t limit,
                                                  bool* has_more,
                                                  const std::string& query,
                                                  const std::vector<std::string>& actions) const {
    if (has_more) *has_more = false;
    if (limit <= 0) limit = 50;
    if (limit > 100) limit = 100;
    // LIKE pattern with the user's text taken literally.
    std::string like;
    if (!query.empty()) {
        like.reserve(query.size() + 2);
        like.push_back('%');
        for (char c : clamp_utf8(query, 128)) {
            if (c == '%' || c == '_' || c == '\\') like.push_back('\\');
            like.push_back(c);
        }
        like.push_back('%');
    }
    // ",kick,ban," — matched with instr so the statement text never
    // varies (statements are cached by SQL). Verbs never contain commas.
    std::string verbs;
    for (size_t i = 0; i < actions.size() && i < 32; ++i) {
        if (actions[i].empty() || actions[i].find(',') != std::string::npos) continue;
        verbs += "," + actions[i];
    }
    if (!verbs.empty()) verbs += ",";
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbAuditEntry> out;
    // The names stored with an entry are the ones at the time; the actor
    // and a member target also match by their current name and nickname.
    Stmt q(db_,
        "SELECT id, ts, actor_uid, actor, action, target_uid, target, channel_id, details FROM audit_log "
        "WHERE (?1 <= 0 OR id < ?1) "
        "AND (?2 = '' OR instr(?2, ',' || action || ',') > 0) "
        "AND (?3 = '' "
        "  OR actor LIKE ?3 ESCAPE '\\' OR target LIKE ?3 ESCAPE '\\' "
        "  OR details LIKE ?3 ESCAPE '\\' OR replace(action, '_', ' ') LIKE ?3 ESCAPE '\\' "
        "  OR (channel_id <> '' AND channel_id IN (SELECT id FROM channels WHERE name LIKE ?3 ESCAPE '\\')) "
        "  OR (actor_uid <> 0 AND actor_uid IN (SELECT uid FROM members "
        "      WHERE nickname LIKE ?3 ESCAPE '\\' OR username LIKE ?3 ESCAPE '\\')) "
        "  OR (target_uid <> 0 AND target_uid IN (SELECT uid FROM members "
        "      WHERE nickname LIKE ?3 ESCAPE '\\' OR username LIKE ?3 ESCAPE '\\')) "
        "  OR target IN (SELECT 'role:' || id FROM roles WHERE name LIKE ?3 ESCAPE '\\')) "
        "ORDER BY id DESC LIMIT ?4;");
    if (!q.s) return out;
    q.bind_int64(1, before_id);
    q.bind_text(2, verbs);
    q.bind_text(3, like);
    q.bind_int(4, limit + 1);
    while (q.step() == SQLITE_ROW) {
        DbAuditEntry e;
        e.id = q.col_int64(0);
        e.timestamp = q.col_int64(1);
        e.actor_uid = q.col_int64(2);
        e.actor = clamp_utf8(q.col_text(3), kMaxUsernameBytes);
        e.action = q.col_text(4);
        e.target_uid = q.col_int64(5);
        // Clamped as read too: rows stored before the caps (review A1).
        e.target = clamp_utf8(q.col_text(6), kMaxAuditTargetBytes);
        e.channel_id = q.col_text(7);
        e.details = clamp_utf8(q.col_text(8), kMaxAuditDetailsBytes);
        out.push_back(std::move(e));
    }
    if (static_cast<int32_t>(out.size()) > limit) {
        out.pop_back();
        if (has_more) *has_more = true;
    }
    return out;
}

void CommunityDb::prune_audit(int64_t cutoff_ts) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM audit_log WHERE ts < ?;");
    if (!q.s) return;
    q.bind_int64(1, cutoff_ts);
    q.step();
}

CommunityDb::PrunedTextResult CommunityDb::prune_text_messages(
    const std::string& channel_id, int64_t cutoff_ts) {
    PrunedTextResult out;
    std::lock_guard<std::mutex> lock(mutex_);

    std::vector<int64_t> doomed;
    {
        Stmt q(db_,
            "SELECT id FROM messages WHERE channel_id=? AND timestamp<?;");
        if (!q.s) return out;
        q.bind_text(1, channel_id);
        q.bind_int64(2, cutoff_ts);
        while (q.step() == SQLITE_ROW) {
            doomed.push_back(q.col_int64(0));
        }
    }
    if (doomed.empty()) return out;

    // Collect any still-present attachment blobs so the caller can unlink
    // them from disk after the DB rows are gone.
    {
        Stmt q(db_,
            "SELECT storage_path FROM attachments "
            "WHERE message_id IN (SELECT id FROM messages "
            "                     WHERE channel_id=? AND timestamp<?) "
            "  AND storage_path IS NOT NULL;");
        if (q.s) {
            q.bind_text(1, channel_id);
            q.bind_int64(2, cutoff_ts);
            while (q.step() == SQLITE_ROW) {
                out.unlink_paths.push_back(q.col_text(0));
            }
        }
    }

    // Single transaction: delete attachment rows tied to the doomed messages,
    // then the messages themselves. We do this manually now that the FK +
    // CASCADE between attachments and messages has been dropped (FK was
    // incompatible with the message_id=0 sentinel for pending uploads).
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return {};   // DB1
    {
        Stmt q(db_,
            "DELETE FROM attachments "
            "WHERE message_id IN (SELECT id FROM messages "
            "                     WHERE channel_id=? AND timestamp<?);");
        if (q.s) {
            q.bind_text(1, channel_id);
            q.bind_int64(2, cutoff_ts);
            q.step();
        }
    }
    {
        Stmt q(db_, "DELETE FROM messages WHERE channel_id=? AND timestamp<?;");
        if (q.s) {
            q.bind_text(1, channel_id);
            q.bind_int64(2, cutoff_ts);
            q.step();
        }
    }
    exec_sql(db_, "COMMIT;");

    out.deleted_ids = std::move(doomed);
    return out;
}

std::vector<PurgedAttachmentInfo> CommunityDb::prune_attachments(
    const std::string& channel_id, int32_t kind, int64_t cutoff_ts) {
    std::vector<PurgedAttachmentInfo> out;
    std::lock_guard<std::mutex> lock(mutex_);

    // Find attachments to tombstone. Scoped by channel via the messages JOIN.
    {
        Stmt q(db_,
            "SELECT a.id, a.message_id, COALESCE(a.storage_path, '') "
            "FROM attachments a "
            "JOIN messages m ON m.id = a.message_id "
            "WHERE m.channel_id=? AND a.kind=? AND a.created_at<? "
            "  AND a.purged_at=0;");
        if (!q.s) return out;
        q.bind_text(1, channel_id);
        q.bind_int(2, kind);
        q.bind_int64(3, cutoff_ts);
        while (q.step() == SQLITE_ROW) {
            PurgedAttachmentInfo p;
            p.attachment_id = q.col_int64(0);
            p.message_id = q.col_int64(1);
            p.storage_path = q.col_text(2);
            out.push_back(std::move(p));
        }
    }
    if (out.empty()) return out;

    // Soft-delete: storage_path→NULL, purged_at→now, using the SAME
    // predicate as the SELECT above (nothing can change in between — one
    // connection, mutex held). This used to be `WHERE id IN (?,?,...)`
    // with one placeholder per row: the first sweep over an old channel
    // with thousands of images exceeded SQLITE_MAX_VARIABLE_NUMBER, the
    // prepare failed silently, and the caller still unlinked the blobs
    // and broadcast tombstones while the rows kept purged_at=0 — so the
    // next sweep found them again, forever.
    const int64_t now = now_seconds();
    Stmt q(db_,
        "UPDATE attachments SET storage_path=NULL, purged_at=? "
        "WHERE id IN (SELECT a.id FROM attachments a "
        "             JOIN messages m ON m.id = a.message_id "
        "             WHERE m.channel_id=? AND a.kind=? AND a.created_at<? "
        "               AND a.purged_at=0);");
    bool ok = false;
    if (q.s) {
        q.bind_int64(1, now);
        q.bind_text(2, channel_id);
        q.bind_int(3, kind);
        q.bind_int64(4, cutoff_ts);
        ok = q.step() == SQLITE_DONE;
        if (ok && sqlite3_changes(db_) != static_cast<int>(out.size())) {
            std::cerr << "[DB] prune_attachments: tombstoned "
                      << sqlite3_changes(db_) << " rows, expected "
                      << out.size() << "\n";
        }
    }
    if (!ok) {
        std::cerr << "[DB] prune_attachments: tombstone UPDATE failed for #"
                  << channel_id << " kind " << kind << ": "
                  << sqlite3_errmsg(db_) << "\n";
        out.clear();   // don't unlink / broadcast what we didn't commit
        return out;
    }
    for (auto& p : out) p.purged_at = now;
    return out;
}

// --- v18: threads & forum channels ---

namespace {
int32_t clamp_auto_archive(int32_t mins) {
    if (mins <= 0) return 1440;
    if (mins <= 60) return 60;
    if (mins <= 1440) return 1440;
    if (mins <= 4320) return 4320;
    return 10080;
}

std::string generate_thread_id(sqlite3* db) {
    // Compact 20-byte filesystem-safe id (`thr_` + 16 hex chars) well within kMaxChannelIdBytes.
    uint64_t seed = static_cast<uint64_t>(
        std::chrono::high_resolution_clock::now().time_since_epoch().count());
    seed ^= reinterpret_cast<uintptr_t>(db) * 0x9e3779b97f4a7c15ULL;
    for (int attempt = 0; attempt < 32; ++attempt) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        char buf[32];
        std::snprintf(buf, sizeof(buf), "thr_%016llx", static_cast<unsigned long long>(seed));
        std::string id(buf);
        Stmt q(db, "SELECT 1 FROM threads WHERE id=? UNION SELECT 1 FROM channels WHERE id=?;");
        if (!q.s) return id;
        q.bind_text(1, id);
        q.bind_text(2, id);
        if (q.step() != SQLITE_ROW) return id;
    }
    return "thr_" + std::to_string(seed);
}

DbThread hydrate_thread_unlocked(sqlite3* db, Stmt& q) {
    DbThread t;
    t.id = q.col_text(0);
    t.parent_channel_id = q.col_text(1);
    t.parent_message_id = q.col_int64(2);
    t.name = q.col_text(3);
    t.creator_uid = q.col_int64(4);
    t.creator_name = q.col_text(5);
    t.created_at = q.col_int64(6);
    t.archived = q.col_int(7) != 0;
    t.archived_at = q.col_int64(8);
    t.locked = q.col_int(9) != 0;
    t.pinned = q.col_int(10) != 0;
    t.auto_archive_minutes = q.col_int(11);
    t.starter_message_id = q.col_int64(12);
    t.message_count = q.col_int(13);
    t.last_message_id = q.col_int64(14);
    t.last_activity_at = q.col_int64(15);
    t.member_count = q.col_int(16);
    t.starter_preview = utf8_prefix(q.col_text(17), 220);
    t.parent_message_sender = q.col_text(18);
    t.parent_message_preview = utf8_prefix(q.col_text(19), 220);

    // Load applied tag ids.
    {
        Stmt tq(db,
            "SELECT tt.tag_id FROM thread_tags tt "
            "LEFT JOIN forum_tags ft ON ft.id = tt.tag_id "
            "WHERE tt.thread_id=? ORDER BY COALESCE(ft.position, 0) ASC, tt.tag_id ASC;");
        if (tq.s) {
            tq.bind_text(1, t.id);
            while (tq.step() == SQLITE_ROW) t.tag_ids.push_back(tq.col_int64(0));
        }
    }
    // Starter message attachment summary for Forum post cards.
    if (t.starter_message_id > 0) {
        Stmt aq(db,
            "SELECT id, kind FROM attachments WHERE message_id=? AND purged_at=0 ORDER BY position ASC;");
        if (aq.s) {
            aq.bind_int64(1, t.starter_message_id);
            while (aq.step() == SQLITE_ROW) {
                t.starter_attachment_count++;
                if (!t.starter_thumbnail_attachment_id && aq.col_int(1) == 0) {
                    t.starter_thumbnail_attachment_id = aq.col_int64(0);
                }
            }
        }
    }
    return t;
}

constexpr const char* kThreadSelect =
    "SELECT th.id, th.parent_channel_id, th.parent_message_id, th.name, th.creator_uid, "
    "  COALESCE(cm.username, ''), th.created_at, th.archived, th.archived_at, th.locked, "
    "  th.pinned, th.auto_archive_minutes, th.starter_message_id, th.message_count, "
    "  th.last_message_id, th.last_activity_at, "
    "  (SELECT COUNT(*) FROM thread_members tm WHERE tm.thread_id = th.id), "
    "  COALESCE(sm.content, ''), COALESCE(pm_u.username, pm.sender, ''), COALESCE(pm.content, '') "
    "FROM threads th "
    "LEFT JOIN members cm ON cm.uid = th.creator_uid "
    "LEFT JOIN messages sm ON sm.id = th.starter_message_id "
    "LEFT JOIN messages pm ON pm.id = th.parent_message_id "
    "LEFT JOIN members pm_u ON pm_u.uid = pm.sender_uid ";
} // namespace

void CommunityDb::migrate_to_v18_threads_forums_() {
    if (!column_exists(db_, "channels", "default_auto_archive_minutes")) {
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN default_auto_archive_minutes INTEGER NOT NULL DEFAULT 1440;");
    }
    if (!column_exists(db_, "channels", "default_forum_sort")) {
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN default_forum_sort INTEGER NOT NULL DEFAULT 0;");
    }
    if (!column_exists(db_, "channels", "require_forum_tag")) {
        exec_sql(db_, "ALTER TABLE channels ADD COLUMN require_forum_tag INTEGER NOT NULL DEFAULT 0;");
    }

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS threads ("
        "  id TEXT PRIMARY KEY,"
        "  parent_channel_id TEXT NOT NULL,"
        "  parent_message_id INTEGER NOT NULL DEFAULT 0,"
        "  name TEXT NOT NULL,"
        "  creator_uid INTEGER NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  archived INTEGER NOT NULL DEFAULT 0,"
        "  archived_at INTEGER NOT NULL DEFAULT 0,"
        "  locked INTEGER NOT NULL DEFAULT 0,"
        "  pinned INTEGER NOT NULL DEFAULT 0,"
        "  auto_archive_minutes INTEGER NOT NULL DEFAULT 1440,"
        "  starter_message_id INTEGER NOT NULL DEFAULT 0,"
        "  announce_message_id INTEGER NOT NULL DEFAULT 0,"
        "  message_count INTEGER NOT NULL DEFAULT 0,"
        "  last_message_id INTEGER NOT NULL DEFAULT 0,"
        "  last_activity_at INTEGER NOT NULL DEFAULT 0"
        ");");
    if (!column_exists(db_, "threads", "announce_message_id")) {
        exec_sql(db_, "ALTER TABLE threads ADD COLUMN announce_message_id INTEGER NOT NULL DEFAULT 0;");
    }
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_threads_parent_activity "
        "ON threads(parent_channel_id, archived, pinned DESC, last_activity_at DESC);");
    exec_sql(db_,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_threads_parent_msg "
        "ON threads(parent_message_id) WHERE parent_message_id > 0;");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS thread_members ("
        "  thread_id TEXT NOT NULL,"
        "  uid INTEGER NOT NULL,"
        "  joined_at INTEGER NOT NULL,"
        "  PRIMARY KEY (thread_id, uid)"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_thread_members_uid "
        "ON thread_members(uid, thread_id);");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS forum_tags ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  channel_id TEXT NOT NULL,"
        "  name TEXT NOT NULL,"
        "  color INTEGER NOT NULL DEFAULT 0,"
        "  emoji TEXT NOT NULL DEFAULT '',"
        "  moderated INTEGER NOT NULL DEFAULT 0,"
        "  position INTEGER NOT NULL DEFAULT 0"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_forum_tags_channel "
        "ON forum_tags(channel_id, position ASC, id ASC);");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS thread_tags ("
        "  thread_id TEXT NOT NULL,"
        "  tag_id INTEGER NOT NULL,"
        "  PRIMARY KEY (thread_id, tag_id)"
        ");");

    if (get_meta_("perm_bits_threads").empty()) {
        Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
        if (q.s) {
            q.bind_int64(1, static_cast<int64_t>(perms::kThreadBits));
            q.step();
        }
        set_meta_("perm_bits_threads", "1");
    }
    set_meta_("schema_version", "18");
}

bool CommunityDb::set_channel_thread_settings(const std::string& channel_id,
                                              std::optional<int32_t> default_auto_archive_minutes,
                                              std::optional<int32_t> default_forum_sort,
                                              std::optional<bool> require_forum_tag) {
    std::lock_guard<std::mutex> lock(mutex_);
    bool ok = true;
    if (default_auto_archive_minutes) {
        Stmt q(db_, "UPDATE channels SET default_auto_archive_minutes=? WHERE id=? AND type IN (0, 3);");
        if (!q.s) return false;
        q.bind_int(1, clamp_auto_archive(*default_auto_archive_minutes));
        q.bind_text(2, channel_id);
        ok = ok && q.step() == SQLITE_DONE;
    }
    if (default_forum_sort) {
        Stmt q(db_, "UPDATE channels SET default_forum_sort=? WHERE id=? AND type=3;");
        if (!q.s) return false;
        q.bind_int(1, *default_forum_sort == 1 ? 1 : 0);
        q.bind_text(2, channel_id);
        ok = ok && q.step() == SQLITE_DONE;
    }
    if (require_forum_tag) {
        Stmt q(db_, "UPDATE channels SET require_forum_tag=? WHERE id=? AND type=3;");
        if (!q.s) return false;
        q.bind_int(1, *require_forum_tag ? 1 : 0);
        q.bind_text(2, channel_id);
        ok = ok && q.step() == SQLITE_DONE;
    }
    return ok;
}

std::vector<DbForumTag> CommunityDb::list_forum_tags(const std::string& channel_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbForumTag> out;
    Stmt q(db_,
        "SELECT id, channel_id, name, color, emoji, moderated, position "
        "FROM forum_tags WHERE channel_id=? ORDER BY position ASC, id ASC;");
    if (!q.s) return out;
    q.bind_text(1, channel_id);
    while (q.step() == SQLITE_ROW) {
        DbForumTag tag;
        tag.id = q.col_int64(0);
        tag.channel_id = q.col_text(1);
        tag.name = q.col_text(2);
        tag.color = static_cast<uint32_t>(q.col_int64(3) & 0xFFFFFF);
        tag.emoji = q.col_text(4);
        tag.moderated = q.col_int(5) != 0;
        tag.position = q.col_int(6);
        out.push_back(std::move(tag));
    }
    return out;
}

std::optional<DbForumTag> CommunityDb::upsert_forum_tag(const std::string& channel_id,
                                                        int64_t tag_id,
                                                        const std::string& raw_name,
                                                        uint32_t color,
                                                        const std::string& raw_emoji,
                                                        bool moderated) {
    const std::string name = clamp_utf8(raw_name, kMaxForumTagNameBytes);
    if (name.empty()) return std::nullopt;
    const std::string emoji = clamp_utf8(raw_emoji, 32);
    const uint32_t masked_color = color & 0xFFFFFF;
    std::lock_guard<std::mutex> lock(mutex_);

    // Ensure channel exists and is a Forum (type == 3).
    {
        Stmt c(db_, "SELECT type FROM channels WHERE id=?;");
        if (!c.s) return std::nullopt;
        c.bind_text(1, channel_id);
        if (c.step() != SQLITE_ROW || c.col_int(0) != 3) return std::nullopt;
    }

    if (tag_id > 0) {
        Stmt u(db_,
            "UPDATE forum_tags SET name=?, color=?, emoji=?, moderated=? "
            "WHERE id=? AND channel_id=?;");
        if (!u.s) return std::nullopt;
        u.bind_text(1, name);
        u.bind_int64(2, static_cast<int64_t>(masked_color));
        u.bind_text(3, emoji);
        u.bind_int(4, moderated ? 1 : 0);
        u.bind_int64(5, tag_id);
        u.bind_text(6, channel_id);
        if (u.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    } else {
        int count = 0;
        {
            Stmt cnt(db_, "SELECT COUNT(*) FROM forum_tags WHERE channel_id=?;");
            if (!cnt.s) return std::nullopt;
            cnt.bind_text(1, channel_id);
            if (cnt.step() == SQLITE_ROW) count = cnt.col_int(0);
        }
        if (count >= static_cast<int>(kMaxForumTagsPerChannel)) return std::nullopt;
        Stmt ins(db_,
            "INSERT INTO forum_tags(channel_id, name, color, emoji, moderated, position) "
            "VALUES(?, ?, ?, ?, ?, ?);");
        if (!ins.s) return std::nullopt;
        ins.bind_text(1, channel_id);
        ins.bind_text(2, name);
        ins.bind_int64(3, static_cast<int64_t>(masked_color));
        ins.bind_text(4, emoji);
        ins.bind_int(5, moderated ? 1 : 0);
        ins.bind_int(6, count);
        if (ins.step() != SQLITE_DONE) return std::nullopt;
        tag_id = sqlite3_last_insert_rowid(db_);
    }

    Stmt sel(db_,
        "SELECT id, channel_id, name, color, emoji, moderated, position "
        "FROM forum_tags WHERE id=?;");
    if (!sel.s) return std::nullopt;
    sel.bind_int64(1, tag_id);
    if (sel.step() != SQLITE_ROW) return std::nullopt;
    DbForumTag out;
    out.id = sel.col_int64(0);
    out.channel_id = sel.col_text(1);
    out.name = sel.col_text(2);
    out.color = static_cast<uint32_t>(sel.col_int64(3) & 0xFFFFFF);
    out.emoji = sel.col_text(4);
    out.moderated = sel.col_int(5) != 0;
    out.position = sel.col_int(6);
    return out;
}

bool CommunityDb::delete_forum_tag(const std::string& channel_id, int64_t tag_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return false;
    bool ok = true;
    {
        Stmt del(db_, "DELETE FROM thread_tags WHERE tag_id=?;");
        if (del.s) { del.bind_int64(1, tag_id); del.step(); }
    }
    int changed = 0;
    {
        Stmt del(db_, "DELETE FROM forum_tags WHERE id=? AND channel_id=?;");
        ok = del.s != nullptr;
        if (ok) {
            del.bind_int64(1, tag_id);
            del.bind_text(2, channel_id);
            ok = del.step() == SQLITE_DONE;
            changed = sqlite3_changes(db_);
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    return ok && changed > 0;
}

std::optional<DbThread> CommunityDb::get_thread(const std::string& thread_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string sql = std::string(kThreadSelect) + "WHERE th.id=?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_text(1, thread_id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return hydrate_thread_unlocked(db_, q);
}

std::optional<DbThread> CommunityDb::get_thread_by_parent_message(int64_t parent_message_id) const {
    if (parent_message_id <= 0) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string sql = std::string(kThreadSelect) + "WHERE th.parent_message_id=?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_int64(1, parent_message_id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return hydrate_thread_unlocked(db_, q);
}

std::optional<DbThread> CommunityDb::create_thread(const std::string& parent_channel_id,
                                                   int64_t parent_message_id,
                                                   const std::string& raw_name,
                                                   int64_t creator_uid,
                                                   int32_t auto_archive_minutes,
                                                   const std::vector<int64_t>& tag_ids,
                                                   int64_t now_ts) {
    const std::string name = clamp_utf8(raw_name, kMaxThreadNameBytes);
    if (name.empty() || creator_uid <= 0) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);

    int32_t parent_type = -1;
    int32_t default_archive = 1440;
    {
        Stmt c(db_, "SELECT type, default_auto_archive_minutes FROM channels WHERE id=?;");
        if (!c.s) return std::nullopt;
        c.bind_text(1, parent_channel_id);
        if (c.step() != SQLITE_ROW) return std::nullopt;
        parent_type = c.col_int(0);
        default_archive = c.col_int(1);
    }
    if (parent_type != 0 && parent_type != 3) return std::nullopt;
    if (parent_type == 3) parent_message_id = 0; // Forum posts don't attach to a text message.

    // Verify parent message belongs to parent_channel_id and doesn't already have a thread.
    if (parent_message_id > 0) {
        Stmt m(db_, "SELECT 1 FROM messages WHERE id=? AND channel_id=?;");
        if (!m.s) return std::nullopt;
        m.bind_int64(1, parent_message_id);
        m.bind_text(2, parent_channel_id);
        if (m.step() != SQLITE_ROW) return std::nullopt;

        Stmt ex(db_, "SELECT 1 FROM threads WHERE parent_message_id=?;");
        if (!ex.s) return std::nullopt;
        ex.bind_int64(1, parent_message_id);
        if (ex.step() == SQLITE_ROW) return std::nullopt;
    }

    const int32_t archive_mins = clamp_auto_archive(auto_archive_minutes > 0 ? auto_archive_minutes : default_archive);
    const std::string id = generate_thread_id(db_);

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;
    bool ok = true;
    {
        Stmt ins(db_,
            "INSERT INTO threads("
            "  id, parent_channel_id, parent_message_id, name, creator_uid, created_at, "
            "  archived, archived_at, locked, pinned, auto_archive_minutes, "
            "  starter_message_id, message_count, last_message_id, last_activity_at"
            ") VALUES(?, ?, ?, ?, ?, ?, 0, 0, 0, 0, ?, 0, 0, 0, ?);");
        ok = ins.s != nullptr;
        if (ok) {
            ins.bind_text(1, id);
            ins.bind_text(2, parent_channel_id);
            ins.bind_int64(3, parent_message_id);
            ins.bind_text(4, name);
            ins.bind_int64(5, creator_uid);
            ins.bind_int64(6, now_ts);
            ins.bind_int(7, archive_mins);
            ins.bind_int64(8, now_ts);
            ok = ins.step() == SQLITE_DONE;
        }
    }
    if (ok) {
        Stmt mem(db_, "INSERT OR IGNORE INTO thread_members(thread_id, uid, joined_at) VALUES(?, ?, ?);");
        ok = mem.s != nullptr;
        if (ok) {
            mem.bind_text(1, id);
            mem.bind_int64(2, creator_uid);
            mem.bind_int64(3, now_ts);
            ok = mem.step() == SQLITE_DONE;
        }
    }
    if (ok && parent_type == 3 && !tag_ids.empty()) {
        size_t added = 0;
        for (int64_t tid : tag_ids) {
            if (added >= kMaxTagsPerThread) break;
            Stmt chk(db_, "SELECT 1 FROM forum_tags WHERE id=? AND channel_id=?;");
            if (!chk.s) continue;
            chk.bind_int64(1, tid);
            chk.bind_text(2, parent_channel_id);
            if (chk.step() != SQLITE_ROW) continue;
            Stmt ins(db_, "INSERT OR IGNORE INTO thread_tags(thread_id, tag_id) VALUES(?, ?);");
            if (ins.s) {
                ins.bind_text(1, id);
                ins.bind_int64(2, tid);
                if (ins.step() == SQLITE_DONE) ++added;
            }
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (!ok) return std::nullopt;

    const std::string sql = std::string(kThreadSelect) + "WHERE th.id=?;";
    Stmt sel(db_, sql.c_str());
    if (!sel.s) return std::nullopt;
    sel.bind_text(1, id);
    if (sel.step() != SQLITE_ROW) return std::nullopt;
    return hydrate_thread_unlocked(db_, sel);
}

bool CommunityDb::set_thread_starter_message(const std::string& thread_id, int64_t message_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE threads SET starter_message_id=? WHERE id=?;");
    if (!q.s) return false;
    q.bind_int64(1, message_id);
    q.bind_text(2, thread_id);
    return q.step() == SQLITE_DONE;
}

bool CommunityDb::set_thread_announce_message(const std::string& thread_id, int64_t message_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE threads SET announce_message_id=? WHERE id=?;");
    if (!q.s) return false;
    q.bind_int64(1, message_id);
    q.bind_text(2, thread_id);
    return q.step() == SQLITE_DONE;
}

std::optional<DbThread> CommunityDb::note_thread_message(const std::string& thread_id,
                                                         int64_t message_id,
                                                         int64_t timestamp,
                                                         int64_t sender_uid,
                                                         bool* out_joined_now) {
    if (out_joined_now) *out_joined_now = false;
    std::lock_guard<std::mutex> lock(mutex_);
    {
        Stmt upd(db_,
            "UPDATE threads SET "
            "  message_count = (SELECT COUNT(*) FROM messages WHERE channel_id = ?), "
            "  last_message_id = ?, "
            "  last_activity_at = ?, "
            "  archived = CASE WHEN locked = 0 THEN 0 ELSE archived END, "
            "  archived_at = CASE WHEN locked = 0 THEN 0 ELSE archived_at END "
            "WHERE id = ?;");
        if (!upd.s) return std::nullopt;
        upd.bind_text(1, thread_id);
        upd.bind_int64(2, message_id);
        upd.bind_int64(3, timestamp);
        upd.bind_text(4, thread_id);
        if (upd.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    }
    if (sender_uid > 0) {
        Stmt mem(db_, "INSERT OR IGNORE INTO thread_members(thread_id, uid, joined_at) VALUES(?, ?, ?);");
        if (mem.s) {
            mem.bind_text(1, thread_id);
            mem.bind_int64(2, sender_uid);
            mem.bind_int64(3, timestamp);
            if (mem.step() == SQLITE_DONE && sqlite3_changes(db_) > 0 && out_joined_now) {
                *out_joined_now = true;
            }
        }
    }
    const std::string sql = std::string(kThreadSelect) + "WHERE th.id=?;";
    Stmt sel(db_, sql.c_str());
    if (!sel.s) return std::nullopt;
    sel.bind_text(1, thread_id);
    if (sel.step() != SQLITE_ROW) return std::nullopt;
    return hydrate_thread_unlocked(db_, sel);
}

void CommunityDb::recompute_thread_stats(const std::string& thread_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt upd(db_,
        "UPDATE threads SET "
        "  message_count = (SELECT COUNT(*) FROM messages WHERE channel_id = ?), "
        "  last_message_id = COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = ?), 0) "
        "WHERE id = ?;");
    if (!upd.s) return;
    upd.bind_text(1, thread_id);
    upd.bind_text(2, thread_id);
    upd.bind_text(3, thread_id);
    upd.step();
}

std::vector<DbThread> CommunityDb::list_threads(const std::string& parent_channel_id,
                                                bool archived,
                                                int64_t before_timestamp,
                                                int32_t limit,
                                                int32_t sort,
                                                const std::vector<int64_t>& filter_tag_ids,
                                                const std::string& query,
                                                bool* has_more) const {
    if (has_more) *has_more = false;
    if (limit <= 0) limit = 50;
    if (limit > 100) limit = 100;
    std::lock_guard<std::mutex> lock(mutex_);

    std::string sql = std::string(kThreadSelect) + "WHERE th.parent_channel_id=? AND th.archived=? ";
    const char* order_col = (sort == 1) ? "th.created_at" : "th.last_activity_at";
    if (before_timestamp > 0) {
        sql += std::string("AND ") + order_col + " < ? ";
    }
    for (size_t i = 0; i < filter_tag_ids.size(); ++i) {
        sql += "AND EXISTS (SELECT 1 FROM thread_tags ft_f WHERE ft_f.thread_id = th.id AND ft_f.tag_id = ?) ";
    }
    if (!query.empty()) {
        sql += "AND (LOWER(th.name) LIKE LOWER(?) OR LOWER(COALESCE(sm.content, '')) LIKE LOWER(?)) ";
    }
    sql += std::string("ORDER BY th.pinned DESC, ") + order_col + " DESC, th.id DESC LIMIT ?;";

    Stmt q(db_, sql.c_str());
    std::vector<DbThread> out;
    if (!q.s) return out;
    int idx = 1;
    q.bind_text(idx++, parent_channel_id);
    q.bind_int(idx++, archived ? 1 : 0);
    if (before_timestamp > 0) q.bind_int64(idx++, before_timestamp);
    for (int64_t tid : filter_tag_ids) q.bind_int64(idx++, tid);
    if (!query.empty()) {
        std::string pattern = "%" + query + "%";
        q.bind_text(idx++, pattern);
        q.bind_text(idx++, pattern);
    }
    q.bind_int(idx++, limit + 1);

    while (q.step() == SQLITE_ROW) {
        out.push_back(hydrate_thread_unlocked(db_, q));
    }
    if (static_cast<int32_t>(out.size()) > limit) {
        out.pop_back();
        if (has_more) *has_more = true;
    }
    return out;
}

std::vector<DbThread> CommunityDb::list_active_joined_threads(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbThread> out;
    const std::string sql = std::string(kThreadSelect) +
        "INNER JOIN thread_members tm_self ON tm_self.thread_id = th.id AND tm_self.uid = ? "
        "WHERE th.archived = 0 "
        "ORDER BY th.pinned DESC, th.last_activity_at DESC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, uid);
    while (q.step() == SQLITE_ROW) {
        out.push_back(hydrate_thread_unlocked(db_, q));
    }
    return out;
}

std::vector<DbThread> CommunityDb::list_active_threads_for_channels(
    const std::vector<std::string>& channel_ids) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbThread> out;
    if (channel_ids.empty()) return out;
    std::string sql = std::string(kThreadSelect) + "WHERE th.archived = 0 AND th.parent_channel_id IN (";
    for (size_t i = 0; i < channel_ids.size(); ++i) {
        if (i > 0) sql += ",";
        sql += "?";
    }
    sql += ") ORDER BY th.pinned DESC, th.last_activity_at DESC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    for (size_t i = 0; i < channel_ids.size(); ++i) {
        q.bind_text(static_cast<int>(i + 1), channel_ids[i]);
    }
    while (q.step() == SQLITE_ROW) {
        out.push_back(hydrate_thread_unlocked(db_, q));
    }
    return out;
}

std::optional<DbThread> CommunityDb::update_thread(const std::string& thread_id,
                                                   std::optional<std::string> raw_name,
                                                   std::optional<bool> archived,
                                                   std::optional<bool> locked,
                                                   std::optional<bool> pinned,
                                                   std::optional<int32_t> auto_archive_minutes,
                                                   bool replace_tags,
                                                   const std::vector<int64_t>& tag_ids,
                                                   int64_t now_ts) {
    std::lock_guard<std::mutex> lock(mutex_);
    std::string parent_channel_id;
    int32_t parent_type = -1;
    {
        Stmt q(db_,
            "SELECT th.parent_channel_id, c.type FROM threads th "
            "JOIN channels c ON c.id = th.parent_channel_id WHERE th.id=?;");
        if (!q.s) return std::nullopt;
        q.bind_text(1, thread_id);
        if (q.step() != SQLITE_ROW) return std::nullopt;
        parent_channel_id = q.col_text(0);
        parent_type = q.col_int(1);
    }

    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;
    bool ok = true;
    if (ok && raw_name) {
        const std::string name = clamp_utf8(*raw_name, kMaxThreadNameBytes);
        if (name.empty()) ok = false;
        else {
            Stmt u(db_, "UPDATE threads SET name=? WHERE id=?;");
            ok = u.s && (u.bind_text(1, name), u.bind_text(2, thread_id), u.step() == SQLITE_DONE);
        }
    }
    if (ok && archived) {
        Stmt u(db_, "UPDATE threads SET archived=?, archived_at=? WHERE id=?;");
        ok = u.s && (u.bind_int(1, *archived ? 1 : 0),
                     u.bind_int64(2, *archived ? now_ts : 0),
                     u.bind_text(3, thread_id),
                     u.step() == SQLITE_DONE);
    }
    if (ok && locked) {
        Stmt u(db_, "UPDATE threads SET locked=? WHERE id=?;");
        ok = u.s && (u.bind_int(1, *locked ? 1 : 0), u.bind_text(2, thread_id), u.step() == SQLITE_DONE);
    }
    if (ok && pinned && parent_type == 3) {
        Stmt u(db_, "UPDATE threads SET pinned=? WHERE id=?;");
        ok = u.s && (u.bind_int(1, *pinned ? 1 : 0), u.bind_text(2, thread_id), u.step() == SQLITE_DONE);
    }
    if (ok && auto_archive_minutes) {
        Stmt u(db_, "UPDATE threads SET auto_archive_minutes=? WHERE id=?;");
        ok = u.s && (u.bind_int(1, clamp_auto_archive(*auto_archive_minutes)),
                     u.bind_text(2, thread_id),
                     u.step() == SQLITE_DONE);
    }
    if (ok && replace_tags && parent_type == 3) {
        Stmt del(db_, "DELETE FROM thread_tags WHERE thread_id=?;");
        ok = del.s && (del.bind_text(1, thread_id), del.step() == SQLITE_DONE);
        size_t added = 0;
        for (int64_t tid : tag_ids) {
            if (!ok || added >= kMaxTagsPerThread) break;
            Stmt chk(db_, "SELECT 1 FROM forum_tags WHERE id=? AND channel_id=?;");
            if (!chk.s) continue;
            chk.bind_int64(1, tid);
            chk.bind_text(2, parent_channel_id);
            if (chk.step() != SQLITE_ROW) continue;
            Stmt ins(db_, "INSERT OR IGNORE INTO thread_tags(thread_id, tag_id) VALUES(?, ?);");
            if (ins.s) {
                ins.bind_text(1, thread_id);
                ins.bind_int64(2, tid);
                if (ins.step() == SQLITE_DONE) ++added;
            }
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (!ok) return std::nullopt;

    const std::string sql = std::string(kThreadSelect) + "WHERE th.id=?;";
    Stmt sel(db_, sql.c_str());
    if (!sel.s) return std::nullopt;
    sel.bind_text(1, thread_id);
    if (sel.step() != SQLITE_ROW) return std::nullopt;
    return hydrate_thread_unlocked(db_, sel);
}

std::optional<CommunityDb::DeleteThreadResult> CommunityDb::delete_thread(const std::string& thread_id) {
    std::lock_guard<std::mutex> lock(mutex_);
    DeleteThreadResult out;
    {
        Stmt q(db_, "SELECT parent_channel_id, parent_message_id, announce_message_id FROM threads WHERE id=?;");
        if (!q.s) return std::nullopt;
        q.bind_text(1, thread_id);
        if (q.step() != SQLITE_ROW) return std::nullopt;
        out.parent_channel_id = q.col_text(0);
        out.parent_message_id = q.col_int64(1);
        out.announce_message_id = q.col_int64(2);
    }
    {
        Stmt q(db_,
            "SELECT COALESCE(storage_path, '') FROM attachments "
            "WHERE channel_id=? OR message_id IN (SELECT id FROM messages WHERE channel_id=?);");
        if (q.s) {
            q.bind_text(1, thread_id);
            q.bind_text(2, thread_id);
            while (q.step() == SQLITE_ROW) {
                std::string p = q.col_text(0);
                if (!p.empty()) out.unlink_paths.push_back(std::move(p));
            }
        }
    }
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return std::nullopt;
    bool ok = true;
    {
        Stmt del(db_,
            "DELETE FROM attachments "
            "WHERE channel_id=? OR message_id IN (SELECT id FROM messages WHERE channel_id=?);");
        if (!del.s) { ok = false; }
        else {
            del.bind_text(1, thread_id);
            del.bind_text(2, thread_id);
            if (del.step() != SQLITE_DONE) ok = false;
        }
    }
    if (ok) {
        for (const char* sql : {
                "DELETE FROM messages WHERE channel_id=?;",
                "DELETE FROM channel_read_cursors WHERE channel_id=?;",
                "DELETE FROM thread_members WHERE thread_id=?;",
                "DELETE FROM thread_tags WHERE thread_id=?;",
                "DELETE FROM threads WHERE id=?;"}) {
            Stmt del(db_, sql);
            if (!del.s) { ok = false; break; }
            del.bind_text(1, thread_id);
            if (del.step() != SQLITE_DONE) { ok = false; break; }
        }
    }
    if (ok && out.announce_message_id > 0) {
        Stmt del(db_, "DELETE FROM messages WHERE id=? AND channel_id=?;");
        if (del.s) {
            del.bind_int64(1, out.announce_message_id);
            del.bind_text(2, out.parent_channel_id);
            if (del.step() != SQLITE_DONE) ok = false;
        }
    }
    exec_sql(db_, ok ? "COMMIT;" : "ROLLBACK;");
    if (!ok) return std::nullopt;
    return out;
}

std::pair<bool, int32_t> CommunityDb::join_thread(const std::string& thread_id, int64_t uid, int64_t now_ts) {
    std::lock_guard<std::mutex> lock(mutex_);
    bool changed = false;
    {
        Stmt ins(db_, "INSERT OR IGNORE INTO thread_members(thread_id, uid, joined_at) VALUES(?, ?, ?);");
        if (ins.s) {
            ins.bind_text(1, thread_id);
            ins.bind_int64(2, uid);
            ins.bind_int64(3, now_ts);
            if (ins.step() == SQLITE_DONE) changed = sqlite3_changes(db_) > 0;
        }
    }
    int32_t count = 0;
    {
        Stmt q(db_, "SELECT COUNT(*) FROM thread_members WHERE thread_id=?;");
        if (q.s) {
            q.bind_text(1, thread_id);
            if (q.step() == SQLITE_ROW) count = q.col_int(0);
        }
    }
    return { changed, count };
}

std::pair<bool, int32_t> CommunityDb::leave_thread(const std::string& thread_id, int64_t uid) {
    std::lock_guard<std::mutex> lock(mutex_);
    bool changed = false;
    {
        Stmt del(db_, "DELETE FROM thread_members WHERE thread_id=? AND uid=?;");
        if (del.s) {
            del.bind_text(1, thread_id);
            del.bind_int64(2, uid);
            if (del.step() == SQLITE_DONE) changed = sqlite3_changes(db_) > 0;
        }
    }
    int32_t count = 0;
    {
        Stmt q(db_, "SELECT COUNT(*) FROM thread_members WHERE thread_id=?;");
        if (q.s) {
            q.bind_text(1, thread_id);
            if (q.step() == SQLITE_ROW) count = q.col_int(0);
        }
    }
    return { changed, count };
}

bool CommunityDb::is_thread_member(const std::string& thread_id, int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT 1 FROM thread_members WHERE thread_id=? AND uid=?;");
    if (!q.s) return false;
    q.bind_text(1, thread_id);
    q.bind_int64(2, uid);
    return q.step() == SQLITE_ROW;
}

std::vector<int64_t> CommunityDb::list_thread_members(const std::string& thread_id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<int64_t> out;
    Stmt q(db_, "SELECT uid FROM thread_members WHERE thread_id=? ORDER BY joined_at ASC;");
    if (!q.s) return out;
    q.bind_text(1, thread_id);
    while (q.step() == SQLITE_ROW) out.push_back(q.col_int64(0));
    return out;
}

std::unordered_set<std::string> CommunityDb::joined_thread_ids(int64_t uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::unordered_set<std::string> out;
    Stmt q(db_, "SELECT thread_id FROM thread_members WHERE uid=?;");
    if (!q.s) return out;
    q.bind_int64(1, uid);
    while (q.step() == SQLITE_ROW) out.insert(q.col_text(0));
    return out;
}

std::vector<DbThread> CommunityDb::sweep_inactive_threads(int64_t now_ts) {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<std::string> ids;
    {
        Stmt q(db_,
            "SELECT id FROM threads "
            "WHERE archived = 0 AND pinned = 0 AND auto_archive_minutes > 0 "
            "  AND (? - last_activity_at) >= (auto_archive_minutes * 60);");
        if (!q.s) return {};
        q.bind_int64(1, now_ts);
        while (q.step() == SQLITE_ROW) ids.push_back(q.col_text(0));
    }
    std::vector<DbThread> out;
    for (const auto& id : ids) {
        Stmt u(db_, "UPDATE threads SET archived=1, archived_at=? WHERE id=? AND archived=0;");
        if (u.s) {
            u.bind_int64(1, now_ts);
            u.bind_text(2, id);
            if (u.step() == SQLITE_DONE && sqlite3_changes(db_) > 0) {
                const std::string sql = std::string(kThreadSelect) + "WHERE th.id=?;";
                Stmt sel(db_, sql.c_str());
                if (sel.s) {
                    sel.bind_text(1, id);
                    if (sel.step() == SQLITE_ROW) out.push_back(hydrate_thread_unlocked(db_, sel));
                }
            }
        }
    }
    return out;
}

// ── v19: mentions, role mentionable, channel read cursors ──────────────────

void CommunityDb::migrate_to_v19_notifications_() {
    if (!column_exists(db_, "roles", "mentionable")) {
        exec_sql(db_, "ALTER TABLE roles ADD COLUMN mentionable INTEGER NOT NULL DEFAULT 0;");
    }
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS channel_read_cursors ("
        "  uid INTEGER NOT NULL,"
        "  channel_id TEXT NOT NULL,"
        "  last_read_id INTEGER NOT NULL DEFAULT 0,"
        "  manual_unread INTEGER NOT NULL DEFAULT 0,"
        "  PRIMARY KEY (uid, channel_id)"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_read_cursors_channel "
        "ON channel_read_cursors(channel_id);");

    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS message_mentions ("
        "  channel_id TEXT NOT NULL,"
        "  message_id INTEGER NOT NULL,"
        "  target_type INTEGER NOT NULL,"
        "  target_id INTEGER NOT NULL"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_mentions_msg "
        "ON message_mentions(message_id);");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_mentions_chan_msg "
        "ON message_mentions(channel_id, message_id);");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_mentions_target "
        "ON message_mentions(target_type, target_id, message_id);");
    exec_sql(db_,
        "CREATE TRIGGER IF NOT EXISTS trg_messages_delete_mentions "
        "AFTER DELETE ON messages BEGIN "
        "  DELETE FROM message_mentions WHERE message_id = OLD.id; "
        "END;");

    // One-time seed on upgrade from <= v18 so existing members don't suddenly
    // see every historical channel as unread.
    if (get_meta_("read_cursors_seeded_v19").empty()) {
        exec_sql(db_,
            "INSERT OR IGNORE INTO channel_read_cursors(uid, channel_id, last_read_id, manual_unread) "
            "SELECT m.uid, c.id, COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = c.id), 0), 0 "
            "FROM members m CROSS JOIN channels c WHERE c.type = 0;");
        set_meta_("read_cursors_seeded_v19", "1");
    }
    set_meta_("schema_version", "19");
}

void CommunityDb::hydrate_mentions_unlocked_(std::vector<DbMessage>& msgs) const {
    if (msgs.empty()) return;
    std::unordered_map<int64_t, size_t> index;
    index.reserve(msgs.size());
    std::string ph;
    ph.reserve(msgs.size() * 2);
    for (size_t i = 0; i < msgs.size(); ++i) {
        index.emplace(msgs[i].id, i);
        if (i > 0) ph.push_back(',');
        ph.push_back('?');
    }
    const std::string sql =
        "SELECT message_id, target_type, target_id FROM message_mentions "
        "WHERE message_id IN (" + ph + ");";
    Stmt q(db_, sql.c_str());
    if (!q.s) return;
    for (size_t i = 0; i < msgs.size(); ++i) {
        q.bind_int64(static_cast<int>(i + 1), msgs[i].id);
    }
    while (q.step() == SQLITE_ROW) {
        const int64_t mid = q.col_int64(0);
        const int ttype = q.col_int(1);
        const int64_t tid = q.col_int64(2);
        auto it = index.find(mid);
        if (it == index.end()) continue;
        auto& m = msgs[it->second];
        if (ttype == 0) m.mentioned_uids.push_back(tid);
        else if (ttype == 1) m.mentioned_role_ids.push_back(tid);
        else if (ttype == 2) m.mentions_everyone = true;
    }
}

void CommunityDb::set_message_mentions(const std::string& channel_id, int64_t message_id,
                                       const DbMentionSet& mentions) {
    if (message_id <= 0) return;
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;
    {
        Stmt del(db_, "DELETE FROM message_mentions WHERE message_id=?;");
        if (del.s) {
            del.bind_int64(1, message_id);
            del.step();
        }
    }
    auto ins_row = [&](int ttype, int64_t tid) {
        Stmt ins(db_,
            "INSERT INTO message_mentions(channel_id, message_id, target_type, target_id) "
            "VALUES(?, ?, ?, ?);");
        if (!ins.s) return;
        ins.bind_text(1, channel_id);
        ins.bind_int64(2, message_id);
        ins.bind_int(3, ttype);
        ins.bind_int64(4, tid);
        ins.step();
    };
    if (mentions.everyone) ins_row(2, 0);
    for (int64_t uid : mentions.uids) ins_row(0, uid);
    for (int64_t rid : mentions.role_ids) ins_row(1, rid);
    exec_sql(db_, "COMMIT;");
}

int32_t CommunityDb::count_unread_mentions_unlocked_(
    int64_t uid,
    const std::string& channel_id,
    int64_t last_read_id,
    const std::vector<int64_t>& user_role_ids) const {
    std::string sql =
        "SELECT COUNT(DISTINCT mm.message_id) FROM message_mentions mm "
        "JOIN messages m ON m.id = mm.message_id "
        "WHERE mm.channel_id = ? AND mm.message_id > ? AND m.sender_uid != ? "
        "  AND ((mm.target_type = 0 AND mm.target_id = ?) OR (mm.target_type = 2)";
    if (!user_role_ids.empty()) {
        sql += " OR (mm.target_type = 1 AND mm.target_id IN (";
        for (size_t i = 0; i < user_role_ids.size(); ++i) {
            if (i > 0) sql.push_back(',');
            sql.push_back('?');
        }
        sql += "))";
    }
    sql += ");";
    Stmt q(db_, sql.c_str());
    if (!q.s) return 0;
    q.bind_text(1, channel_id);
    q.bind_int64(2, last_read_id);
    q.bind_int64(3, uid);
    q.bind_int64(4, uid);
    for (size_t i = 0; i < user_role_ids.size(); ++i) {
        q.bind_int64(static_cast<int>(5 + i), user_role_ids[i]);
    }
    if (q.step() != SQLITE_ROW) return 0;
    return q.col_int(0);
}

DbChannelReadState CommunityDb::set_channel_read_cursor(
    int64_t uid,
    const std::string& channel_id,
    int64_t up_to_id,
    bool mark_unread,
    const std::vector<int64_t>& user_role_ids) {
    DbChannelReadState out;
    out.channel_id = channel_id;
    std::lock_guard<std::mutex> lock(mutex_);

    int64_t max_id = 0;
    {
        Stmt q(db_, "SELECT COALESCE(MAX(id), 0) FROM messages WHERE channel_id=?;");
        if (q.s) {
            q.bind_text(1, channel_id);
            if (q.step() == SQLITE_ROW) max_id = q.col_int64(0);
        }
    }

    int64_t target = up_to_id;
    if (!mark_unread && target <= 0) {
        target = max_id;
    }
    if (target < 0) target = 0;
    if (max_id > 0 && target > max_id) target = max_id;

    int64_t cur_read = 0;
    bool has_row = false;
    {
        Stmt q(db_, "SELECT last_read_id FROM channel_read_cursors WHERE uid=? AND channel_id=?;");
        if (q.s) {
            q.bind_int64(1, uid);
            q.bind_text(2, channel_id);
            if (q.step() == SQLITE_ROW) {
                has_row = true;
                cur_read = q.col_int64(0);
            }
        }
    }

    int64_t next_read = target;
    if (!mark_unread && has_row && cur_read > next_read) {
        next_read = cur_read;
    }
    const int manual_flag = mark_unread ? 1 : 0;

    {
        Stmt up(db_,
            "INSERT INTO channel_read_cursors(uid, channel_id, last_read_id, manual_unread) "
            "VALUES(?, ?, ?, ?) "
            "ON CONFLICT(uid, channel_id) DO UPDATE SET "
            "  last_read_id = excluded.last_read_id, "
            "  manual_unread = excluded.manual_unread;");
        if (up.s) {
            up.bind_int64(1, uid);
            up.bind_text(2, channel_id);
            up.bind_int64(3, next_read);
            up.bind_int(4, manual_flag);
            up.step();
        }
    }

    out.last_read_id = next_read;
    out.manual_unread = mark_unread;
    out.mention_count = count_unread_mentions_unlocked_(uid, channel_id, next_read, user_role_ids);
    return out;
}

void CommunityDb::mark_server_read(int64_t uid, const std::vector<std::string>& channel_ids) {
    if (channel_ids.empty()) return;
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) return;
    for (const auto& cid : channel_ids) {
        Stmt up(db_,
            "INSERT INTO channel_read_cursors(uid, channel_id, last_read_id, manual_unread) "
            "VALUES(?, ?, COALESCE((SELECT MAX(id) FROM messages WHERE channel_id=?), 0), 0) "
            "ON CONFLICT(uid, channel_id) DO UPDATE SET "
            "  last_read_id = MAX(channel_read_cursors.last_read_id, excluded.last_read_id), "
            "  manual_unread = 0;");
        if (up.s) {
            up.bind_int64(1, uid);
            up.bind_text(2, cid);
            up.bind_text(3, cid);
            up.step();
        }
    }
    exec_sql(db_, "COMMIT;");
}

std::vector<DbChannelReadState> CommunityDb::get_user_read_states(
    int64_t uid,
    const std::vector<std::string>& channel_ids,
    const std::vector<int64_t>& user_role_ids) const {
    std::vector<DbChannelReadState> out;
    if (channel_ids.empty()) return out;
    std::lock_guard<std::mutex> lock(mutex_);

    std::unordered_map<std::string, std::pair<int64_t, bool>> cursors;
    {
        Stmt q(db_, "SELECT channel_id, last_read_id, manual_unread FROM channel_read_cursors WHERE uid=?;");
        if (q.s) {
            q.bind_int64(1, uid);
            while (q.step() == SQLITE_ROW) {
                cursors.emplace(q.col_text(0), std::make_pair(q.col_int64(1), q.col_int(2) != 0));
            }
        }
    }

    out.reserve(channel_ids.size());
    for (const auto& cid : channel_ids) {
        DbChannelReadState rs;
        rs.channel_id = cid;
        auto it = cursors.find(cid);
        if (it != cursors.end()) {
            rs.last_read_id = it->second.first;
            rs.manual_unread = it->second.second;
        }
        rs.mention_count = count_unread_mentions_unlocked_(uid, cid, rs.last_read_id, user_role_ids);
        out.push_back(std::move(rs));
    }
    return out;
}

// ── v20: message reactions ─────────────────────────────────────────────────

void CommunityDb::migrate_to_v20_reactions_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS message_reactions ("
        "  channel_id TEXT NOT NULL,"
        "  message_id INTEGER NOT NULL,"
        "  uid INTEGER NOT NULL,"
        "  emoji TEXT NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  PRIMARY KEY (message_id, uid, emoji)"
        ");");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_reactions_msg "
        "ON message_reactions(message_id, created_at);");
    exec_sql(db_,
        "CREATE INDEX IF NOT EXISTS idx_reactions_chan "
        "ON message_reactions(channel_id, message_id);");
    exec_sql(db_,
        "CREATE TRIGGER IF NOT EXISTS trg_messages_delete_reactions "
        "AFTER DELETE ON messages BEGIN "
        "  DELETE FROM message_reactions WHERE message_id = OLD.id; "
        "END;");
    if (get_meta_("reaction_perms_seeded_v20").empty()) {
        Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
        if (q.s) {
            q.bind_int64(1, static_cast<int64_t>(perms::kReactionBits));
            q.step();
        }
        set_meta_("reaction_perms_seeded_v20", "1");
    }
    set_meta_("schema_version", "20");
}

void CommunityDb::hydrate_reactions_unlocked_(std::vector<DbMessage>& msgs, int64_t viewer_uid) const {
    if (msgs.empty()) return;
    std::unordered_map<int64_t, size_t> msg_index;
    msg_index.reserve(msgs.size());
    std::string ph;
    ph.reserve(msgs.size() * 2);
    for (size_t i = 0; i < msgs.size(); ++i) {
        msg_index.emplace(msgs[i].id, i);
        if (i > 0) ph.push_back(',');
        ph.push_back('?');
    }
    const std::string sql =
        "SELECT message_id, emoji, uid, created_at FROM message_reactions "
        "WHERE message_id IN (" + ph + ") ORDER BY message_id, created_at ASC, uid ASC;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return;
    for (size_t i = 0; i < msgs.size(); ++i) {
        q.bind_int64(static_cast<int>(i + 1), msgs[i].id);
    }

    struct GroupKey {
        std::string emoji;
        size_t pos = 0;
    };
    std::vector<std::unordered_map<std::string, size_t>> emoji_pos(msgs.size());
    while (q.step() == SQLITE_ROW) {
        const int64_t mid = q.col_int64(0);
        const std::string emoji = q.col_text(1);
        const int64_t uid = q.col_int64(2);
        auto it = msg_index.find(mid);
        if (it == msg_index.end()) continue;
        const size_t mi = it->second;
        auto& map = emoji_pos[mi];
        auto& list = msgs[mi].reactions;
        auto eit = map.find(emoji);
        if (eit == map.end()) {
            const size_t idx = list.size();
            map.emplace(emoji, idx);
            DbReactionSummary s;
            s.emoji = emoji;
            s.count = 1;
            s.me = (viewer_uid > 0 && uid == viewer_uid);
            s.sample_uids.push_back(uid);
            list.push_back(std::move(s));
        } else {
            auto& s = list[eit->second];
            s.count += 1;
            if (viewer_uid > 0 && uid == viewer_uid) s.me = true;
            if (s.sample_uids.size() < kReactionSampleUidsCap) s.sample_uids.push_back(uid);
        }
    }
}

static void fetch_emoji_reaction_state(sqlite3* db, int64_t message_id, const std::string& emoji,
                                       int32_t& out_count, std::vector<int64_t>& out_sample_uids) {
    out_count = 0;
    out_sample_uids.clear();
    {
        Stmt c(db, "SELECT COUNT(*) FROM message_reactions WHERE message_id=? AND emoji=?;");
        if (c.s) {
            c.bind_int64(1, message_id);
            c.bind_text(2, emoji);
            if (c.step() == SQLITE_ROW) out_count = c.col_int(0);
        }
    }
    if (out_count > 0) {
        Stmt s(db,
            "SELECT uid FROM message_reactions WHERE message_id=? AND emoji=? "
            "ORDER BY created_at ASC, uid ASC LIMIT ?;");
        if (s.s) {
            s.bind_int64(1, message_id);
            s.bind_text(2, emoji);
            s.bind_int(3, static_cast<int>(kReactionSampleUidsCap));
            while (s.step() == SQLITE_ROW) out_sample_uids.push_back(s.col_int64(0));
        }
    }
}

DbReactionToggleResult CommunityDb::toggle_reaction(const std::string& channel_id,
                                                    int64_t message_id,
                                                    int64_t uid,
                                                    const std::string& emoji,
                                                    bool can_add) {
    DbReactionToggleResult res;
    if (channel_id.empty() || message_id <= 0 || uid <= 0 || emoji.empty()) {
        res.error = "Invalid reaction request.";
        return res;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) {
        res.error = "Database busy.";
        return res;
    }

    bool msg_exists = false;
    {
        Stmt chk(db_, "SELECT 1 FROM messages WHERE id=? AND channel_id=?;");
        if (chk.s) {
            chk.bind_int64(1, message_id);
            chk.bind_text(2, channel_id);
            msg_exists = (chk.step() == SQLITE_ROW);
        }
    }
    if (!msg_exists) {
        exec_sql(db_, "ROLLBACK;");
        res.error = "Message not found.";
        return res;
    }
    res.message_found = true;

    bool exists = false;
    {
        Stmt chk(db_, "SELECT 1 FROM message_reactions WHERE message_id=? AND uid=? AND emoji=?;");
        if (chk.s) {
            chk.bind_int64(1, message_id);
            chk.bind_int64(2, uid);
            chk.bind_text(3, emoji);
            exists = (chk.step() == SQLITE_ROW);
        }
    }

    if (exists) {
        Stmt del(db_, "DELETE FROM message_reactions WHERE message_id=? AND uid=? AND emoji=?;");
        if (!del.s) {
            exec_sql(db_, "ROLLBACK;");
            res.error = "Failed to remove reaction.";
            return res;
        }
        del.bind_int64(1, message_id);
        del.bind_int64(2, uid);
        del.bind_text(3, emoji);
        if (del.step() != SQLITE_DONE) {
            exec_sql(db_, "ROLLBACK;");
            res.error = "Failed to remove reaction.";
            return res;
        }
        res.added = false;
    } else {
        if (!can_add) {
            exec_sql(db_, "ROLLBACK;");
            res.permission_denied = true;
            res.error = "You don't have permission to add reactions here.";
            return res;
        }
        bool emoji_present = false;
        {
            Stmt echk(db_, "SELECT 1 FROM message_reactions WHERE message_id=? AND emoji=? LIMIT 1;");
            if (echk.s) {
                echk.bind_int64(1, message_id);
                echk.bind_text(2, emoji);
                emoji_present = (echk.step() == SQLITE_ROW);
            }
        }
        if (!emoji_present) {
            int32_t distinct = 0;
            Stmt dchk(db_, "SELECT COUNT(DISTINCT emoji) FROM message_reactions WHERE message_id=?;");
            if (dchk.s) {
                dchk.bind_int64(1, message_id);
                if (dchk.step() == SQLITE_ROW) distinct = dchk.col_int(0);
            }
            if (distinct >= kMaxUniqueReactionsPerMessage) {
                exec_sql(db_, "ROLLBACK;");
                res.limit_reached = true;
                res.error = "This message has reached the maximum of 20 reactions.";
                return res;
            }
        }
        const int64_t now = static_cast<int64_t>(std::time(nullptr));
        Stmt ins(db_,
            "INSERT INTO message_reactions(channel_id, message_id, uid, emoji, created_at) "
            "VALUES(?, ?, ?, ?, ?);");
        if (!ins.s) {
            exec_sql(db_, "ROLLBACK;");
            res.error = "Failed to add reaction.";
            return res;
        }
        ins.bind_text(1, channel_id);
        ins.bind_int64(2, message_id);
        ins.bind_int64(3, uid);
        ins.bind_text(4, emoji);
        ins.bind_int64(5, now);
        if (ins.step() != SQLITE_DONE) {
            exec_sql(db_, "ROLLBACK;");
            res.error = "Failed to add reaction.";
            return res;
        }
        res.added = true;
    }

    fetch_emoji_reaction_state(db_, message_id, emoji, res.new_count, res.sample_uids);
    if (!exec_sql(db_, "COMMIT;")) {
        exec_sql(db_, "ROLLBACK;");
        res.error = "Failed to save reaction.";
        return res;
    }
    res.ok = true;
    return res;
}

DbReactionRemoveResult CommunityDb::remove_reactions(const std::string& channel_id,
                                                     int64_t message_id,
                                                     const std::string& emoji,
                                                     int64_t target_uid) {
    DbReactionRemoveResult res;
    if (channel_id.empty() || message_id <= 0) {
        res.error = "Invalid reaction remove request.";
        return res;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    if (!exec_sql(db_, "BEGIN IMMEDIATE;")) {
        res.error = "Database busy.";
        return res;
    }

    bool msg_exists = false;
    {
        Stmt chk(db_, "SELECT 1 FROM messages WHERE id=? AND channel_id=?;");
        if (chk.s) {
            chk.bind_int64(1, message_id);
            chk.bind_text(2, channel_id);
            msg_exists = (chk.step() == SQLITE_ROW);
        }
    }
    if (!msg_exists) {
        exec_sql(db_, "ROLLBACK;");
        res.error = "Message not found.";
        return res;
    }
    res.message_found = true;

    if (emoji.empty() && target_uid <= 0) {
        Stmt del(db_, "DELETE FROM message_reactions WHERE message_id=? AND channel_id=?;");
        if (!del.s) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to clear reactions."; return res; }
        del.bind_int64(1, message_id);
        del.bind_text(2, channel_id);
        if (del.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to clear reactions."; return res; }
        res.removed_count = sqlite3_changes(db_);
    } else if (!emoji.empty() && target_uid <= 0) {
        Stmt del(db_, "DELETE FROM message_reactions WHERE message_id=? AND channel_id=? AND emoji=?;");
        if (!del.s) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to clear emoji reactions."; return res; }
        del.bind_int64(1, message_id);
        del.bind_text(2, channel_id);
        del.bind_text(3, emoji);
        if (del.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to clear emoji reactions."; return res; }
        res.removed_count = sqlite3_changes(db_);
    } else if (!emoji.empty() && target_uid > 0) {
        Stmt del(db_, "DELETE FROM message_reactions WHERE message_id=? AND channel_id=? AND emoji=? AND uid=?;");
        if (!del.s) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to remove reaction."; return res; }
        del.bind_int64(1, message_id);
        del.bind_text(2, channel_id);
        del.bind_text(3, emoji);
        del.bind_int64(4, target_uid);
        if (del.step() != SQLITE_DONE) { exec_sql(db_, "ROLLBACK;"); res.error = "Failed to remove reaction."; return res; }
        res.removed_count = sqlite3_changes(db_);
        fetch_emoji_reaction_state(db_, message_id, emoji, res.new_count, res.sample_uids);
    } else {
        exec_sql(db_, "ROLLBACK;");
        res.error = "Emoji is required when specifying a target user.";
        return res;
    }

    if (!exec_sql(db_, "COMMIT;")) {
        exec_sql(db_, "ROLLBACK;");
        res.error = "Failed to save reaction removal.";
        return res;
    }
    res.ok = true;
    return res;
}

std::vector<DbReactionUserGroup> CommunityDb::list_reaction_users(const std::string& channel_id,
                                                                  int64_t message_id,
                                                                  const std::string& emoji) const {
    std::vector<DbReactionUserGroup> out;
    if (channel_id.empty() || message_id <= 0) return out;
    std::lock_guard<std::mutex> lock(mutex_);

    const std::string sql = emoji.empty()
        ? "SELECT r.emoji, r.uid, COALESCE(m.username, '') "
          "FROM message_reactions r "
          "LEFT JOIN members m ON m.uid = r.uid "
          "WHERE r.message_id=? AND r.channel_id=? "
          "ORDER BY (SELECT MIN(r2.created_at) FROM message_reactions r2 "
          "          WHERE r2.message_id = r.message_id AND r2.emoji = r.emoji) ASC, "
          "         r.emoji ASC, r.created_at ASC, r.uid ASC;"
        : "SELECT r.emoji, r.uid, COALESCE(m.username, '') "
          "FROM message_reactions r "
          "LEFT JOIN members m ON m.uid = r.uid "
          "WHERE r.message_id=? AND r.channel_id=? AND r.emoji=? "
          "ORDER BY r.created_at ASC, r.uid ASC;";

    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, message_id);
    q.bind_text(2, channel_id);
    if (!emoji.empty()) q.bind_text(3, emoji);

    std::unordered_map<std::string, size_t> pos;
    while (q.step() == SQLITE_ROW) {
        const std::string em = q.col_text(0);
        const int64_t uid = q.col_int64(1);
        const std::string uname = q.col_text(2);
        auto it = pos.find(em);
        size_t idx = 0;
        if (it == pos.end()) {
            idx = out.size();
            pos.emplace(em, idx);
            DbReactionUserGroup g;
            g.emoji = em;
            out.push_back(std::move(g));
        } else {
            idx = it->second;
        }
        auto& g = out[idx];
        g.total_count += 1;
        if (static_cast<int32_t>(g.users.size()) < kMaxReactionUsersPerEmoji) {
            g.users.push_back(DbReactionUser{uid, uname});
        }
    }
    return out;
}

// ── v21: community soundboards ──────────────────────────────────────────────

void CommunityDb::migrate_to_v21_soundboard_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS soundboard_sounds ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  name TEXT NOT NULL,"
        "  emoji TEXT NOT NULL DEFAULT '',"
        "  uploader_uid INTEGER NOT NULL,"
        "  created_at INTEGER NOT NULL,"
        "  duration_ms INTEGER NOT NULL,"
        "  size_bytes INTEGER NOT NULL,"
        "  volume_percent INTEGER NOT NULL DEFAULT 100,"
        "  sha256 TEXT NOT NULL,"
        "  storage_path TEXT NOT NULL"
        ");");
    if (get_meta_("soundboard_perms_seeded_v21").empty()) {
        Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
        if (q.s) {
            q.bind_int64(1, static_cast<int64_t>(perms::kSoundboardBits));
            q.step();
        }
        set_meta_("soundboard_perms_seeded_v21", "1");
    }
    set_meta_("schema_version", "21");
}

static DbSoundboardConfig clamp_soundboard_config(const DbSoundboardConfig& in) {
    DbSoundboardConfig c = in;
    c.max_sounds = std::clamp(c.max_sounds, kMinSoundboardMaxSounds, kMaxSoundboardMaxSounds);
    c.max_file_bytes = std::clamp(c.max_file_bytes, kMinSoundboardMaxFileBytes, kMaxSoundboardMaxFileBytes);
    c.max_duration_ms = std::clamp(c.max_duration_ms, kMinSoundboardMaxDurationMs, kMaxSoundboardMaxDurationMs);
    c.max_concurrent_plays = std::clamp(c.max_concurrent_plays, kMinSoundboardMaxConcurrent, kMaxSoundboardMaxConcurrent);
    return c;
}

DbSoundboardConfig CommunityDb::soundboard_config() const {
    std::lock_guard<std::mutex> lock(mutex_);
    DbSoundboardConfig c;
    auto parse_i32 = [&](const char* key, int32_t fallback) -> int32_t {
        const std::string v = get_meta_(key);
        if (v.empty()) return fallback;
        try { return static_cast<int32_t>(std::stoll(v)); } catch (...) { return fallback; }
    };
    auto parse_i64 = [&](const char* key, int64_t fallback) -> int64_t {
        const std::string v = get_meta_(key);
        if (v.empty()) return fallback;
        try { return std::stoll(v); } catch (...) { return fallback; }
    };
    c.max_sounds = parse_i32("soundboard_max_sounds", kDefaultSoundboardMaxSounds);
    c.max_file_bytes = parse_i64("soundboard_max_file_bytes", kDefaultSoundboardMaxFileBytes);
    c.max_duration_ms = parse_i32("soundboard_max_duration_ms", kDefaultSoundboardMaxDurationMs);
    c.max_concurrent_plays = parse_i32("soundboard_max_concurrent", kDefaultSoundboardMaxConcurrent);
    return clamp_soundboard_config(c);
}

DbSoundboardConfig CommunityDb::set_soundboard_config(const DbSoundboardConfig& cfg) {
    const DbSoundboardConfig c = clamp_soundboard_config(cfg);
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("soundboard_max_sounds", std::to_string(c.max_sounds));
    set_meta_("soundboard_max_file_bytes", std::to_string(c.max_file_bytes));
    set_meta_("soundboard_max_duration_ms", std::to_string(c.max_duration_ms));
    set_meta_("soundboard_max_concurrent", std::to_string(c.max_concurrent_plays));
    return c;
}

static DbSoundboardSound read_soundboard_row(Stmt& q) {
    DbSoundboardSound s;
    s.id = q.col_int64(0);
    s.name = clamp_utf8(q.col_text(1), kMaxSoundboardNameBytes);
    s.emoji = clamp_utf8(q.col_text(2), kMaxSoundboardEmojiBytes);
    s.uploader_uid = q.col_int64(3);
    s.created_at = q.col_int64(4);
    s.duration_ms = q.col_int(5);
    s.size_bytes = q.col_int64(6);
    s.volume_percent = std::clamp(q.col_int(7), 10, 200);
    s.sha256 = q.col_text(8);
    s.storage_path = q.col_text(9);
    s.uploader_name = clamp_utf8(q.col_text(10), kMaxUsernameBytes);
    return s;
}

std::vector<DbSoundboardSound> CommunityDb::list_soundboard_sounds() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbSoundboardSound> out;
    Stmt q(db_,
        "SELECT s.id, s.name, s.emoji, s.uploader_uid, s.created_at, s.duration_ms, "
        "       s.size_bytes, s.volume_percent, s.sha256, s.storage_path, "
        "       COALESCE(m.username, '') "
        "FROM soundboard_sounds s "
        "LEFT JOIN members m ON m.uid = s.uploader_uid "
        "ORDER BY s.id ASC;");
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) {
        out.push_back(read_soundboard_row(q));
    }
    return out;
}

std::optional<DbSoundboardSound> CommunityDb::get_soundboard_sound(int64_t id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "SELECT s.id, s.name, s.emoji, s.uploader_uid, s.created_at, s.duration_ms, "
        "       s.size_bytes, s.volume_percent, s.sha256, s.storage_path, "
        "       COALESCE(m.username, '') "
        "FROM soundboard_sounds s "
        "LEFT JOIN members m ON m.uid = s.uploader_uid "
        "WHERE s.id = ?;");
    if (!q.s) return std::nullopt;
    q.bind_int64(1, id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return read_soundboard_row(q);
}

int32_t CommunityDb::count_soundboard_sounds() const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT COUNT(*) FROM soundboard_sounds;");
    if (q.s && q.step() == SQLITE_ROW) return q.col_int(0);
    return 0;
}

int64_t CommunityDb::insert_soundboard_sound(const DbSoundboardSound& sound) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "INSERT INTO soundboard_sounds(name, emoji, uploader_uid, created_at, duration_ms, "
        "  size_bytes, volume_percent, sha256, storage_path) "
        "VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?);");
    if (!q.s) return 0;
    q.bind_text(1, clamp_utf8(sound.name, kMaxSoundboardNameBytes));
    q.bind_text(2, clamp_utf8(sound.emoji, kMaxSoundboardEmojiBytes));
    q.bind_int64(3, sound.uploader_uid);
    q.bind_int64(4, sound.created_at > 0 ? sound.created_at : now_seconds());
    q.bind_int(5, sound.duration_ms);
    q.bind_int64(6, sound.size_bytes);
    q.bind_int(7, std::clamp(sound.volume_percent, 10, 200));
    q.bind_text(8, sound.sha256);
    q.bind_text(9, sound.storage_path);
    if (q.step() != SQLITE_DONE) return 0;
    return sqlite3_last_insert_rowid(db_);
}

bool CommunityDb::set_soundboard_storage_path(int64_t id, const std::string& storage_path) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE soundboard_sounds SET storage_path = ? WHERE id = ?;");
    if (!q.s) return false;
    q.bind_text(1, storage_path);
    q.bind_int64(2, id);
    return q.step() == SQLITE_DONE;
}

std::optional<DbSoundboardSound> CommunityDb::update_soundboard_sound(int64_t id,
                                                                      const std::string& name,
                                                                      const std::string& emoji,
                                                                      int32_t volume_percent) {
    const std::string clean_name = clamp_utf8(name, kMaxSoundboardNameBytes);
    const std::string clean_emoji = clamp_utf8(emoji, kMaxSoundboardEmojiBytes);
    const int32_t vol = std::clamp(volume_percent, 10, 200);
    if (clean_name.empty()) return std::nullopt;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        Stmt q(db_, "UPDATE soundboard_sounds SET name = ?, emoji = ?, volume_percent = ? WHERE id = ?;");
        if (!q.s) return std::nullopt;
        q.bind_text(1, clean_name);
        q.bind_text(2, clean_emoji);
        q.bind_int(3, vol);
        q.bind_int64(4, id);
        if (q.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    }
    return get_soundboard_sound(id);
}

std::optional<DbSoundboardSound> CommunityDb::delete_soundboard_sound(int64_t id) {
    auto existing = get_soundboard_sound(id);
    if (!existing) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM soundboard_sounds WHERE id = ?;");
    if (!q.s) return std::nullopt;
    q.bind_int64(1, id);
    if (q.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    return existing;
}

// ── v22: community server-side clipping & Clips Gallery ─────────────────────

void CommunityDb::migrate_to_v22_clips_() {
    exec_sql(db_,
        "CREATE TABLE IF NOT EXISTS clips ("
        "  id INTEGER PRIMARY KEY AUTOINCREMENT,"
        "  is_published INTEGER NOT NULL DEFAULT 0,"
        "  upload_status TEXT NOT NULL DEFAULT 'ready',"
        "  title TEXT NOT NULL DEFAULT '',"
        "  clipped_by_uid INTEGER NOT NULL,"
        "  streamer_uid INTEGER NOT NULL,"
        "  channel_id TEXT NOT NULL DEFAULT '',"
        "  created_at INTEGER NOT NULL,"
        "  expires_at INTEGER NOT NULL DEFAULT 0,"
        "  duration_ms INTEGER NOT NULL DEFAULT 0,"
        "  width INTEGER NOT NULL DEFAULT 0,"
        "  height INTEGER NOT NULL DEFAULT 0,"
        "  size_bytes INTEGER NOT NULL DEFAULT 0,"
        "  expected_size INTEGER NOT NULL DEFAULT 0,"
        "  storage_path TEXT NOT NULL DEFAULT '',"
        "  thumbnail_path TEXT NOT NULL DEFAULT '',"
        "  sealed_keys BLOB,"
        "  codec INTEGER NOT NULL DEFAULT 1,"
        "  stream_id TEXT NOT NULL DEFAULT '',"
        "  source_app TEXT NOT NULL DEFAULT ''"
        ");");
    if (!column_exists(db_, "clips", "source_app")) {
        exec_sql(db_, "ALTER TABLE clips ADD COLUMN source_app TEXT NOT NULL DEFAULT '';");
    }
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_clips_owner ON clips(clipped_by_uid, is_published, created_at DESC);");
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_clips_gallery ON clips(is_published, upload_status, created_at DESC);");
    exec_sql(db_, "CREATE INDEX IF NOT EXISTS idx_clips_expires ON clips(expires_at);");
    if (get_meta_("clip_perms_seeded_v22").empty()) {
        Stmt q(db_, "UPDATE roles SET permissions = permissions | ? WHERE is_default = 1;");
        if (q.s) {
            q.bind_int64(1, static_cast<int64_t>(perms::kClipBits));
            q.step();
        }
        set_meta_("clip_perms_seeded_v22", "1");
    }
    set_meta_("schema_version", "22");
}

void CommunityDb::migrate_to_v23_voice_user_limit_() {
    if (!column_exists(db_, "channels", "voice_user_limit")) {
        if (!exec_sql(db_, "ALTER TABLE channels ADD COLUMN voice_user_limit INTEGER NOT NULL DEFAULT 0;")) {
            std::cerr << "[DB] v23 (channels.voice_user_limit) migration failed\n";
            return;
        }
    }
    set_meta_("schema_version", "23");
}

static DbClipConfig clamp_clip_config(const DbClipConfig& in) {
    DbClipConfig c = in;
    c.dvr_mode = std::clamp(c.dvr_mode, 0, 2);
    c.max_clippable_streams = std::clamp(c.max_clippable_streams, 0, kMaxClipMaxStreams);
    c.max_duration_secs = std::clamp(c.max_duration_secs, kMinClipMaxDurationSecs, kMaxClipMaxDurationSecs);
    c.dvr_buffer_cap_mb = std::clamp(c.dvr_buffer_cap_mb, kMinClipDvrCapMb, kMaxClipDvrCapMb);
    c.clip_storage_cap_mb = std::clamp(c.clip_storage_cap_mb, kMinClipStorageCapMb, kMaxClipStorageCapMb);
    c.private_retention_days = std::clamp(c.private_retention_days, 1, 365);
    c.gallery_retention_days = std::clamp(c.gallery_retention_days, 0, 3650);
    return c;
}

DbClipConfig CommunityDb::clip_config() const {
    std::lock_guard<std::mutex> lock(mutex_);
    DbClipConfig c;
    auto parse_i32 = [&](const char* key, int32_t fallback) -> int32_t {
        const std::string v = get_meta_(key);
        if (v.empty()) return fallback;
        try { return static_cast<int32_t>(std::stoll(v)); } catch (...) { return fallback; }
    };
    c.dvr_mode = parse_i32("clip_dvr_mode", kDefaultClipDvrMode);
    c.max_clippable_streams = parse_i32("clip_max_streams", kDefaultClipMaxStreams);
    c.max_duration_secs = parse_i32("clip_max_duration_secs", kDefaultClipMaxDurationSecs);
    c.dvr_buffer_cap_mb = parse_i32("clip_dvr_cap_mb", kDefaultClipDvrCapMb);
    c.clip_storage_cap_mb = parse_i32("clip_storage_cap_mb", kDefaultClipStorageCapMb);
    c.private_retention_days = parse_i32("clip_private_retention_days", kDefaultClipPrivateRetentionDays);
    c.gallery_retention_days = parse_i32("clip_gallery_retention_days", kDefaultClipGalleryRetentionDays);
    return clamp_clip_config(c);
}

DbClipConfig CommunityDb::set_clip_config(const DbClipConfig& cfg) {
    const DbClipConfig c = clamp_clip_config(cfg);
    std::lock_guard<std::mutex> lock(mutex_);
    set_meta_("clip_dvr_mode", std::to_string(c.dvr_mode));
    set_meta_("clip_max_streams", std::to_string(c.max_clippable_streams));
    set_meta_("clip_max_duration_secs", std::to_string(c.max_duration_secs));
    set_meta_("clip_dvr_cap_mb", std::to_string(c.dvr_buffer_cap_mb));
    set_meta_("clip_storage_cap_mb", std::to_string(c.clip_storage_cap_mb));
    set_meta_("clip_private_retention_days", std::to_string(c.private_retention_days));
    set_meta_("clip_gallery_retention_days", std::to_string(c.gallery_retention_days));
    return c;
}

int64_t CommunityDb::total_clips_bytes() const {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "SELECT COALESCE(SUM(size_bytes), 0) FROM clips;");
    if (q.s && q.step() == SQLITE_ROW) return q.col_int64(0);
    return 0;
}

static DbClip read_clip_row(Stmt& q) {
    DbClip c;
    c.id = q.col_int64(0);
    c.is_published = q.col_int(1) != 0;
    c.upload_status = q.col_text(2);
    c.title = clamp_utf8(q.col_text(3), kMaxClipTitleBytes);
    c.clipped_by_uid = q.col_int64(4);
    c.streamer_uid = q.col_int64(5);
    c.channel_id = q.col_text(6);
    c.created_at = q.col_int64(7);
    c.expires_at = q.col_int64(8);
    c.duration_ms = q.col_int(9);
    c.width = static_cast<uint32_t>(std::max(0, q.col_int(10)));
    c.height = static_cast<uint32_t>(std::max(0, q.col_int(11)));
    c.size_bytes = q.col_int64(12);
    c.expected_size = q.col_int64(13);
    c.storage_path = q.col_text(14);
    c.thumbnail_path = q.col_text(15);
    c.sealed_keys = q.col_blob(16);
    c.codec = q.col_int(17);
    c.stream_id = q.col_text(18);
    c.source_app = clamp_utf8(q.col_text(19), kMaxClipSourceAppBytes);
    c.clipped_by_name = clamp_utf8(q.col_text(20), kMaxUsernameBytes);
    c.streamer_name = clamp_utf8(q.col_text(21), kMaxUsernameBytes);
    return c;
}

static constexpr const char* kClipSelectPrefix =
    "SELECT c.id, c.is_published, c.upload_status, c.title, c.clipped_by_uid, c.streamer_uid, "
    "       c.channel_id, c.created_at, c.expires_at, c.duration_ms, c.width, c.height, "
    "       c.size_bytes, c.expected_size, c.storage_path, c.thumbnail_path, c.sealed_keys, "
    "       c.codec, c.stream_id, c.source_app, COALESCE(mc.username, ''), COALESCE(ms.username, '') "
    "FROM clips c "
    "LEFT JOIN members mc ON mc.uid = c.clipped_by_uid "
    "LEFT JOIN members ms ON ms.uid = c.streamer_uid ";

int64_t CommunityDb::insert_clip(const DbClip& clip) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "INSERT INTO clips(is_published, upload_status, title, clipped_by_uid, streamer_uid, "
        "  channel_id, created_at, expires_at, duration_ms, width, height, size_bytes, "
        "  expected_size, storage_path, thumbnail_path, sealed_keys, codec, stream_id, source_app) "
        "VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?);");
    if (!q.s) return 0;
    q.bind_int(1, clip.is_published ? 1 : 0);
    q.bind_text(2, clip.upload_status.empty() ? "ready" : clip.upload_status);
    q.bind_text(3, clamp_utf8(clip.title, kMaxClipTitleBytes));
    q.bind_int64(4, clip.clipped_by_uid);
    q.bind_int64(5, clip.streamer_uid);
    q.bind_text(6, clip.channel_id);
    q.bind_int64(7, clip.created_at > 0 ? clip.created_at : now_seconds());
    q.bind_int64(8, clip.expires_at);
    q.bind_int(9, clip.duration_ms);
    q.bind_int(10, static_cast<int>(clip.width));
    q.bind_int(11, static_cast<int>(clip.height));
    q.bind_int64(12, clip.size_bytes);
    q.bind_int64(13, clip.expected_size);
    q.bind_text(14, clip.storage_path);
    q.bind_text(15, clip.thumbnail_path);
    q.bind_blob_or_null(16, clip.sealed_keys);
    q.bind_int(17, clip.codec);
    q.bind_text(18, clip.stream_id);
    q.bind_text(19, clamp_utf8(clip.source_app, kMaxClipSourceAppBytes));
    if (q.step() != SQLITE_DONE) return 0;
    return sqlite3_last_insert_rowid(db_);
}

bool CommunityDb::set_clip_paths(int64_t id,
                                 const std::string& storage_path,
                                 const std::string& thumbnail_path,
                                 int64_t size_bytes) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE clips SET storage_path = ?, thumbnail_path = ?, size_bytes = ? WHERE id = ?;");
    if (!q.s) return false;
    q.bind_text(1, storage_path);
    q.bind_text(2, thumbnail_path);
    q.bind_int64(3, size_bytes);
    q.bind_int64(4, id);
    return q.step() == SQLITE_DONE;
}

bool CommunityDb::update_clip_frozen(int64_t id,
                                     int32_t duration_ms,
                                     uint32_t width,
                                     uint32_t height,
                                     int64_t size_bytes,
                                     int32_t codec,
                                     const std::string& storage_path,
                                     const std::string& thumbnail_path) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_,
        "UPDATE clips SET duration_ms = ?, width = ?, height = ?, size_bytes = ?, "
        "  codec = ?, storage_path = ?, thumbnail_path = ? WHERE id = ?;");
    if (!q.s) return false;
    q.bind_int(1, duration_ms);
    q.bind_int(2, static_cast<int>(width));
    q.bind_int(3, static_cast<int>(height));
    q.bind_int64(4, size_bytes);
    q.bind_int(5, codec);
    q.bind_text(6, storage_path);
    q.bind_text(7, thumbnail_path);
    q.bind_int64(8, id);
    return q.step() == SQLITE_DONE;
}

bool CommunityDb::set_clip_thumbnail_path(int64_t id, const std::string& thumbnail_path) {
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "UPDATE clips SET thumbnail_path = ? WHERE id = ?;");
    if (!q.s) return false;
    q.bind_text(1, thumbnail_path);
    q.bind_int64(2, id);
    return q.step() == SQLITE_DONE;
}

std::optional<DbClip> CommunityDb::finalize_published_clip(int64_t id, int64_t size_bytes) {
    {
        std::lock_guard<std::mutex> lock(mutex_);
        Stmt q(db_, "UPDATE clips SET upload_status = 'ready', size_bytes = ? WHERE id = ? AND is_published = 1;");
        if (!q.s) return std::nullopt;
        q.bind_int64(1, size_bytes);
        q.bind_int64(2, id);
        if (q.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    }
    return get_clip(id);
}

std::optional<DbClip> CommunityDb::get_clip(int64_t id) const {
    std::lock_guard<std::mutex> lock(mutex_);
    const std::string sql = std::string(kClipSelectPrefix) + "WHERE c.id = ?;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return std::nullopt;
    q.bind_int64(1, id);
    if (q.step() != SQLITE_ROW) return std::nullopt;
    return read_clip_row(q);
}

std::vector<DbClip> CommunityDb::list_my_private_clips(int64_t owner_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbClip> out;
    const std::string sql = std::string(kClipSelectPrefix) +
        "WHERE c.is_published = 0 AND c.upload_status = 'ready' AND c.clipped_by_uid = ? "
        "ORDER BY c.created_at DESC, c.id DESC LIMIT 200;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, owner_uid);
    while (q.step() == SQLITE_ROW) out.push_back(read_clip_row(q));
    return out;
}

std::vector<DbClip> CommunityDb::list_gallery_clips() const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbClip> out;
    const std::string sql = std::string(kClipSelectPrefix) +
        "WHERE c.is_published = 1 AND c.upload_status = 'ready' "
        "ORDER BY c.created_at DESC, c.id DESC LIMIT 500;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    while (q.step() == SQLITE_ROW) {
        auto c = read_clip_row(q);
        c.sealed_keys.clear();
        out.push_back(std::move(c));
    }
    return out;
}

std::vector<DbClip> CommunityDb::list_unshared_clips_for_mod(int64_t exclude_uid) const {
    std::lock_guard<std::mutex> lock(mutex_);
    std::vector<DbClip> out;
    const std::string sql = std::string(kClipSelectPrefix) +
        "WHERE c.is_published = 0 AND c.upload_status = 'ready' AND c.clipped_by_uid != ? "
        "ORDER BY c.created_at DESC, c.id DESC LIMIT 500;";
    Stmt q(db_, sql.c_str());
    if (!q.s) return out;
    q.bind_int64(1, exclude_uid);
    while (q.step() == SQLITE_ROW) {
        auto c = read_clip_row(q);
        // Zero-knowledge moderation invariant: never expose sealed_keys or thumbnails.
        c.sealed_keys.clear();
        c.thumbnail_path.clear();
        out.push_back(std::move(c));
    }
    return out;
}

std::optional<DbClip> CommunityDb::delete_clip(int64_t id) {
    auto existing = get_clip(id);
    if (!existing) return std::nullopt;
    std::lock_guard<std::mutex> lock(mutex_);
    Stmt q(db_, "DELETE FROM clips WHERE id = ?;");
    if (!q.s) return std::nullopt;
    q.bind_int64(1, id);
    if (q.step() != SQLITE_DONE || sqlite3_changes(db_) == 0) return std::nullopt;
    return existing;
}

std::vector<DbClip> CommunityDb::prune_expired_clips(int64_t now_ts, int64_t uploading_cutoff_ts) {
    std::vector<DbClip> doomed;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        const std::string sql = std::string(kClipSelectPrefix) +
            "WHERE (c.expires_at > 0 AND c.expires_at < ?) "
            "   OR (c.upload_status = 'uploading' AND c.created_at < ?);";
        Stmt q(db_, sql.c_str());
        if (!q.s) return doomed;
        q.bind_int64(1, now_ts);
        q.bind_int64(2, uploading_cutoff_ts);
        while (q.step() == SQLITE_ROW) doomed.push_back(read_clip_row(q));
        if (!doomed.empty()) {
            Stmt del(db_,
                "DELETE FROM clips "
                "WHERE (expires_at > 0 AND expires_at < ?) "
                "   OR (upload_status = 'uploading' AND created_at < ?);");
            if (del.s) {
                del.bind_int64(1, now_ts);
                del.bind_int64(2, uploading_cutoff_ts);
                del.step();
            }
        }
    }
    return doomed;
}

} // namespace chatproj
