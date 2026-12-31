#pragma once
// Authorization resolver for the community server (permissions v2).
//
// One place that answers "may `user` do `action` (in `channel`, to
// `target`)?". Handlers used to inline `db->has_permission(user, bit)`
// plus ad-hoc owner / hierarchy checks fifteen times over; adding the
// channel dimension (per-channel overwrites) would have meant editing
// every one of them. Now a handler does
//
//     if (auto a = authz.check(Action::SendMessage, {user, channel}); !a) {
//         fail(a.reason); return;
//     }
//
// and the rules live here. See
// docs/superpowers/specs/2026-08-22-permissions-v2-design.md and
// docs/superpowers/specs/2026-10-09-permissions-v3-design.md.
#include <chrono>
#include <cstdint>
#include <ctime>
#include <optional>
#include <string>
#include <vector>

#include "db.hpp"

namespace chatproj {

enum class Action {
    // Server-wide (base permissions; overwrites don't apply).
    ManageServer,       // picture, name/description
    ManageRoles,        // role CRUD + assignment (hierarchy checked by caller on the role)
    ManageInvites,      // everyone's invites (list / revoke); implies create
    CreateInvite,       // CREATE_INVITE or MANAGE_INVITES; list / revoke own
    ViewBans,
    KickMember,         // + can_moderate(target)
    BanMember,          // + can_moderate(target)
    UnbanMember,
    ManageNicknameOf,   // self: CHANGE_NICKNAME; others: MANAGE_NICKNAMES + can_manage(target)
    CreateChannel,      // MANAGE_CHANNELS server-wide (no channel yet)
    ReorderChannels,    // MANAGE_CHANNELS server-wide
    ViewAuditLog,
    TimeoutMember,      // MODERATE_MEMBERS + can_moderate(target), never the owner
    TransferOwnership,  // owner only

    // Voice moderation (v3): resolved in the TARGET's current voice
    // channel (ctx.channel_id; "" = not in voice → server-wide bits).
    // Mute / Deafen enforce can_manage(target) and never allow targeting
    // the owner; MoveMember (move, disconnect, set frequency) allows
    // acting on anyone including higher roles and the owner.
    MuteMember,         // MUTE_MEMBERS + can_manage
    DeafenMember,       // DEAFEN_MEMBERS + can_manage
    MoveMember,         // MOVE_MEMBERS (move + disconnect + set frequency; ignores hierarchy)

    // Channel-scoped (channel_permissions: base → overwrites).
    ViewChannel,
    SendMessage,
    AttachFiles,
    ReadHistory,
    ConnectVoice,
    Stream,
    ManageChannel,      // retention, bitrate, rename, delete
    WipeChannel,
    DeleteOthersMessage,
    ManageOverwrites,   // MANAGE_ROLES in the channel
    ViewOverwrites,     // MANAGE_ROLES or MANAGE_CHANNELS in the channel
    // Threads & Forums (resolved against parent channel).
    CreatePublicThread,
    SendMessageInThread,
    ManageThreads,
    // Message reactions.
    AddReaction,        // ADD_REACTIONS in the channel (or thread's parent)
    ManageReactions,    // MANAGE_REACTIONS in the channel (or thread's parent)
    // Soundboards.
    UseSoundboard,      // USE_SOUNDBOARD in the voice channel
    ManageSoundboard,   // MANAGE_SOUNDBOARD server-wide (upload/edit/delete)
    // Server-side Clips & Gallery.
    CreateClip,         // CREATE_CLIP in the voice channel
    ViewClipsGallery,   // VIEW_CLIPS_GALLERY server-wide
    ManageClips,        // MANAGE_CLIPS server-wide (delete any published or unshared clip)
};

// Users by uid (docs/superpowers/specs/2026-10-15-uid-identity-design.md).
struct AuthCtx {
    int64_t user = 0;
    std::string channel_id;   // channel-scoped actions
    int64_t target = 0;       // target's uid for moderation actions
};

struct AuthResult {
    bool ok = false;
    std::string reason;       // user-facing, uniform across handlers
    explicit operator bool() const { return ok; }
};

class Authorizer {
public:
    explicit Authorizer(const CommunityDb& db) : db_(db) {}

    // Hierarchy: strictly higher level only. Level = highest ASSIGNED role
    // position (0 with none), owner = INT32_MAX. Two members who only hold
    // `everyone` can't moderate each other even if `everyone` carries
    // KICK_MEMBERS — grant a real role. ADMINISTRATOR never bypasses this.
    // Used for the heavy actions: kick, ban, timeout, roles.
    bool can_moderate(int64_t actor, int64_t target) const {
        return db_.member_level(actor) > db_.member_level(target);
    }

    // The light actions (nicknames, voice moderation) also work between
    // peers: members whose highest role is the same one, when that role
    // has "members can manage each other" on (v3).
    bool can_manage(int64_t actor, int64_t target) const {
        return can_moderate(actor, target) || db_.are_peers(actor, target);
    }

    // Active timeout end (unix seconds) or 0. A timed-out member can't send,
    // attach, join voice or stream; everything else (reading, presence)
    // keeps working. The owner can't be timed out (can_moderate forbids
    // it) so no bypass is needed here.
    int64_t timeout_until(int64_t user) const {
        auto m = db_.get_member(user);
        if (!m || m->timed_out_until == 0) return 0;
        const int64_t now = std::chrono::duration_cast<std::chrono::seconds>(
            std::chrono::system_clock::now().time_since_epoch()).count();
        return m->timed_out_until > now ? m->timed_out_until : 0;
    }

    uint64_t channel_permissions(int64_t user, const std::string& channel_id) const {
        return db_.channel_permissions(user, channel_id);
    }

    // Channels the user can VIEW, in display order. A category is listed
    // when the user can view it or any channel under it (v3: hiding a
    // category hides its synced channels, and an empty hidden header
    // shouldn't linger). Never a hidden category with nothing under it,
    // so the client's "nearest category above" stays right.
    std::vector<DbChannel> visible_channels(int64_t user) const {
        std::vector<DbChannel> out;
        std::optional<DbChannel> pending_category;
        for (auto& ch : db_.list_channels()) {
            const bool viewable = (channel_permissions(user, ch.id) & perms::kViewChannel) != 0;
            if (ch.type == 2) {
                pending_category.reset();
                if (viewable) out.push_back(std::move(ch));
                else pending_category = std::move(ch);
                continue;
            }
            if (!viewable) continue;
            if (pending_category) {
                out.push_back(std::move(*pending_category));
                pending_category.reset();
            }
            out.push_back(std::move(ch));
        }
        return out;
    }

    // Purely passive actions stay available while timed out — a benched
    // member can still read. Everything else is suppressed (M4).
    static bool is_passive_action(Action a) {
        switch (a) {
            case Action::ViewChannel:
            case Action::ReadHistory:
            case Action::ViewBans:
            case Action::ViewAuditLog:
            case Action::ViewOverwrites:
            case Action::ViewClipsGallery:
                return true;
            default:
                return false;
        }
    }

    AuthResult check(Action action, const AuthCtx& ctx) const {
        // A timed-out member is benched: every non-passive action is denied
        // while the timeout is active — not just sending/voice, but any
        // management or moderation power they hold (M4). The owner can never
        // be timed out (can_moderate forbids it), so no bypass is needed.
        if (!is_passive_action(action)) {
            if (auto t = timed_out(ctx)) return *t;
        }
        switch (action) {
            // ---- server-wide ----
            case Action::ManageServer:
                return base(ctx, perms::kManageServer, "You don't have permission to manage this server.");
            case Action::ManageRoles:
                return base(ctx, perms::kManageRoles, "You don't have permission to manage roles.");
            case Action::ManageInvites:
                return base(ctx, perms::kManageInvites, "You don't have permission to manage invites.");
            case Action::CreateInvite:
                return (db_.has_permission(ctx.user, perms::kCreateInvite) ||
                        db_.has_permission(ctx.user, perms::kManageInvites))
                    ? ok() : deny("You don't have permission to create invites.");
            case Action::ViewBans:
                return base(ctx, perms::kBanMembers, "You don't have permission to view bans.");
            case Action::UnbanMember:
                return base(ctx, perms::kBanMembers, "You don't have permission to unban members.");
            case Action::CreateChannel:
            case Action::ReorderChannels:
                return base(ctx, perms::kManageChannels, "You don't have permission to manage channels.");
            case Action::ViewAuditLog:
                return base(ctx, perms::kViewAuditLog, "You don't have permission to view the audit log.");
            case Action::TimeoutMember: {
                auto r = base(ctx, perms::kModerateMembers, "You don't have permission to time out members.");
                if (!r) return r;
                if (ctx.target == db_.owner_uid()) return deny("The server owner can't be timed out.");
                if (ctx.target == ctx.user) return deny("You can't time yourself out.");
                if (!can_moderate(ctx.user, ctx.target)) {
                    return deny("You can't time out a member with an equal or higher role.");
                }
                return ok();
            }
            case Action::MuteMember:
                return voice_mod(ctx, perms::kMuteMembers, "You don't have permission to server-mute members.");
            case Action::DeafenMember:
                return voice_mod(ctx, perms::kDeafenMembers, "You don't have permission to server-deafen members.");
            case Action::MoveMember:
                return ctx.channel_id.empty()
                    ? base(ctx, perms::kMoveMembers, "You don't have permission to move members.")
                    : channel(ctx, perms::kMoveMembers, "You don't have permission to move members.");
            case Action::TransferOwnership:
                return ctx.user == db_.owner_uid() ? ok() : deny("Only the server owner can transfer ownership.");
            case Action::KickMember: {
                auto r = base(ctx, perms::kKickMembers, "You don't have permission to kick members.");
                if (!r) return r;
                return moderation_target(ctx, "kick");
            }
            case Action::BanMember: {
                auto r = base(ctx, perms::kBanMembers, "You don't have permission to ban members.");
                if (!r) return r;
                return moderation_target(ctx, "ban");
            }
            case Action::ManageNicknameOf: {
                if (ctx.target == ctx.user) {
                    return base(ctx, perms::kChangeNickname, "You don't have permission to change your nickname.");
                }
                auto r = base(ctx, perms::kManageNicknames, "You don't have permission to manage nicknames.");
                if (!r) return r;
                if (!can_manage(ctx.user, ctx.target)) {
                    return deny("You can't change the nickname of a member with an equal or higher role.");
                }
                return ok();
            }

            // ---- channel-scoped ----
            case Action::ViewChannel:
                return channel(ctx, perms::kViewChannel, "You can't see this channel.");
            case Action::SendMessage:
                return channel(ctx, perms::kSendMessages, "You don't have permission to send messages here.");
            case Action::AttachFiles:
                return channel(ctx, perms::kAttachFiles, "You don't have permission to attach files here.");
            case Action::ReadHistory:
                return channel(ctx, perms::kReadHistory, "You don't have permission to read this channel's history.");
            case Action::ConnectVoice:
                return channel(ctx, perms::kConnectVoice, "You don't have permission to join this voice channel.");
            case Action::Stream:
                return channel(ctx, perms::kStream, "You don't have permission to stream here.");
            case Action::ManageChannel:
                return channel(ctx, perms::kManageChannels, "You don't have permission to edit this channel.");
            case Action::WipeChannel:
                return channel(ctx, perms::kManageChannels, "You don't have permission to wipe channel history.");
            case Action::DeleteOthersMessage:
                return channel(ctx, perms::kManageMessages, "You don't have permission to delete this message.");
            case Action::ManageOverwrites:
                return channel(ctx, perms::kManageRoles, "You don't have permission to edit this channel's permissions.");
            case Action::ViewOverwrites: {
                const uint64_t p = channel_permissions(ctx.user, ctx.channel_id);
                if ((p & perms::kManageRoles) || (p & perms::kManageChannels)) return ok();
                return deny("You don't have permission to view this channel's permissions.");
            }
            case Action::CreatePublicThread:
                return channel(ctx, perms::kCreatePublicThreads, "You don't have permission to create threads or forum posts here.");
            case Action::SendMessageInThread:
                return channel(ctx, perms::kSendMessagesInThreads, "You don't have permission to send messages in threads here.");
            case Action::ManageThreads:
                return channel(ctx, perms::kManageThreads, "You don't have permission to manage threads here.");
            case Action::AddReaction:
                return channel(ctx, perms::kAddReactions, "You don't have permission to add reactions here.");
            case Action::ManageReactions:
                return channel(ctx, perms::kManageReactions, "You don't have permission to manage reactions here.");
            case Action::UseSoundboard:
                return channel(ctx, perms::kUseSoundboard, "You don't have permission to use the soundboard here.");
            case Action::ManageSoundboard:
                return base(ctx, perms::kManageSoundboard, "You don't have permission to manage soundboards.");
            case Action::CreateClip:
                return channel(ctx, perms::kCreateClip, "You don't have permission to create clips here.");
            case Action::ViewClipsGallery:
                return base(ctx, perms::kViewClipsGallery, "You don't have permission to view the server clips gallery.");
            case Action::ManageClips:
                return base(ctx, perms::kManageClips, "You don't have permission to manage server clips.");
        }
        return deny("Not allowed.");
    }

private:
    static AuthResult ok() { return AuthResult{true, ""}; }
    static AuthResult deny(const char* why) { return AuthResult{false, why}; }

    // Non-empty denial when the user is timed out; empty (ok=false,
    // reason="") otherwise — callers use it as `if (auto t = ...) return t;`
    // via the operator bool on `ok`, so return a denial only when active.
    std::optional<AuthResult> timed_out(const AuthCtx& ctx) const {
        const int64_t until = timeout_until(ctx.user);
        if (until == 0) return std::nullopt;
        return AuthResult{false, "You are timed out until " + format_time(until) + "."};
    }
    static std::string format_time(int64_t ts) {
        std::time_t t = static_cast<std::time_t>(ts);
        char buf[32];
        std::tm tm{};
#ifdef _WIN32
        gmtime_s(&tm, &t);
#else
        gmtime_r(&t, &tm);
#endif
        std::strftime(buf, sizeof(buf), "%Y-%m-%d %H:%M UTC", &tm);
        return buf;
    }

    AuthResult base(const AuthCtx& ctx, uint64_t bit, const char* why) const {
        return db_.has_permission(ctx.user, bit) ? ok() : deny(why);
    }
    AuthResult channel(const AuthCtx& ctx, uint64_t bit, const char* why) const {
        return (channel_permissions(ctx.user, ctx.channel_id) & bit) == bit ? ok() : deny(why);
    }
    // Voice moderation: the bit in the target's channel (server-wide when
    // they aren't in voice), then owner / hierarchy-or-peer.
    AuthResult voice_mod(const AuthCtx& ctx, uint64_t bit, const char* why) const {
        auto r = ctx.channel_id.empty() ? base(ctx, bit, why) : channel(ctx, bit, why);
        if (!r) return r;
        if (ctx.target == db_.owner_uid()) return deny("The server owner can't be voice-moderated.");
        if (!can_manage(ctx.user, ctx.target)) {
            return deny("You can't voice-moderate a member with an equal or higher role.");
        }
        return ok();
    }
    AuthResult moderation_target(const AuthCtx& ctx, const char* verb) const {
        if (ctx.target == db_.owner_uid()) {
            return deny(verb[0] == 'k' ? "Cannot kick the server owner."
                                       : "Cannot ban the server owner.");
        }
        if (ctx.target == ctx.user) {
            return deny(verb[0] == 'k' ? "Use leave to remove yourself." : "Cannot ban yourself.");
        }
        if (!can_moderate(ctx.user, ctx.target)) {
            return deny(verb[0] == 'k'
                ? "You can't kick a member with an equal or higher role."
                : "You can't ban a member with an equal or higher role.");
        }
        return ok();
    }

    const CommunityDb& db_;
};

} // namespace chatproj
