//! Permission bits and the hierarchy rules (`features/servers/permissions.ts`, which
//! mirrors `src/community/authz.hpp`). The server is authoritative: this only decides
//! what the UI offers.

use std::collections::HashMap;

use crate::ids::Uid;
use crate::stores::community::{Member, Role};

/// Permission bits: `chatproj.Permission` in `proto/messages.proto`. Wire contract:
/// values never change, new bits are appended.
pub mod perm {
    pub const ADMINISTRATOR: u64 = 1;
    pub const MANAGE_SERVER: u64 = 2;
    pub const MANAGE_CHANNELS: u64 = 4;
    pub const MANAGE_ROLES: u64 = 8;
    pub const KICK_MEMBERS: u64 = 16;
    pub const BAN_MEMBERS: u64 = 32;
    pub const MANAGE_MESSAGES: u64 = 64;
    pub const MANAGE_INVITES: u64 = 128;
    pub const MANAGE_NICKNAMES: u64 = 256;
    pub const SEND_MESSAGES: u64 = 1024;
    pub const CONNECT_VOICE: u64 = 2048;
    pub const STREAM: u64 = 4096;
    // permissions v2 (per-channel overwrites)
    pub const VIEW_CHANNEL: u64 = 8192;
    pub const READ_HISTORY: u64 = 16384;
    pub const ATTACH_FILES: u64 = 32768;
    // server management + moderation
    pub const VIEW_AUDIT_LOG: u64 = 65536;
    pub const MODERATE_MEMBERS: u64 = 131072;
    // permissions v3
    /// Was VOICE_MODERATE (same bit).
    pub const MUTE_MEMBERS: u64 = 262144;
    pub const DEAFEN_MEMBERS: u64 = 524288;
    pub const MOVE_MEMBERS: u64 = 1048576;
    pub const CREATE_INVITE: u64 = 2097152;
    pub const CHANGE_NICKNAME: u64 = 4194304;
    pub const EMBED_LINKS: u64 = 8388608;
    pub const SPEAK: u64 = 16777216;
    // threads & forums
    pub const CREATE_PUBLIC_THREADS: u64 = 33554432;
    pub const SEND_MESSAGES_IN_THREADS: u64 = 67108864;
    pub const MANAGE_THREADS: u64 = 134217728;
    // notifications & mentions
    pub const MENTION_EVERYONE: u64 = 268435456;
    // message reactions
    pub const ADD_REACTIONS: u64 = 536870912;
    pub const MANAGE_REACTIONS: u64 = 1073741824;
    // soundboards (64-bit bits beyond protobuf int32 enum range)
    pub const USE_SOUNDBOARD: u64 = 2147483648;
    pub const MANAGE_SOUNDBOARD: u64 = 4294967296;
    // server-side clips & gallery
    pub const CREATE_CLIP: u64 = 8589934592;
    pub const VIEW_CLIPS_GALLERY: u64 = 17179869184;
    pub const MANAGE_CLIPS: u64 = 34359738368;

    /// "Every permission": what owners and ADMINISTRATOR holders resolve to. The
    /// renderer's `Number.MAX_SAFE_INTEGER` (all 53 bits a JS number keeps exact).
    pub const ALL: u64 = (1 << 53) - 1;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionGroup {
    General,
    Members,
    Text,
    Voice,
}

pub const PERMISSION_GROUPS: [PermissionGroup; 4] = [
    PermissionGroup::General,
    PermissionGroup::Members,
    PermissionGroup::Text,
    PermissionGroup::Voice,
];

impl PermissionGroup {
    pub fn label(self) -> &'static str {
        match self {
            PermissionGroup::General => "General",
            PermissionGroup::Members => "Members",
            PermissionGroup::Text => "Text",
            PermissionGroup::Voice => "Voice",
        }
    }
}

pub struct EditablePermission {
    pub bit: u64,
    pub label: &'static str,
    pub description: &'static str,
    pub group: PermissionGroup,
}

const fn editable(bit: u64, label: &'static str, description: &'static str, group: PermissionGroup) -> EditablePermission {
    EditablePermission { bit, label, description, group }
}

/// The permission bits surfaced in role editors and the per-channel overwrite editor, in
/// display order (grouped). Every bit here is enforced server-side.
pub const EDITABLE_PERMISSIONS: [EditablePermission; 35] = {
    use PermissionGroup::*;
    [
        editable(perm::ADMINISTRATOR, "Administrator", "Grants every permission. Hierarchy still applies.", General),
        editable(perm::VIEW_CHANNEL, "View Channel", "See the channel and receive its messages and presence.", General),
        editable(perm::MANAGE_SERVER, "Manage Server", "Change the server name, description, picture and storage settings.", General),
        editable(perm::MANAGE_ROLES, "Manage Roles", "Create, edit and assign roles below their own; edit channel permissions.", General),
        editable(perm::MANAGE_CHANNELS, "Manage Channels", "Create, edit, reorder and delete channels; retention, slowmode and wipes.", General),
        editable(perm::MANAGE_SOUNDBOARD, "Manage Soundboard", "Upload, edit and delete server soundboard clips.", General),
        editable(perm::VIEW_CLIPS_GALLERY, "View Clips Gallery", "Browse, watch and download published clips in Server Clips.", General),
        editable(perm::MANAGE_CLIPS, "Manage Clips", "Delete any published gallery clip or unshared private clip (metadata only).", General),
        editable(perm::VIEW_AUDIT_LOG, "View Audit Log", "See who did what in server settings.", General),
        editable(perm::CREATE_INVITE, "Create Invite", "Invite people, and see or revoke their own invites.", Members),
        editable(perm::MANAGE_INVITES, "Manage Invites", "See and revoke everyone's invites.", Members),
        editable(perm::CHANGE_NICKNAME, "Change Nickname", "Set their own nickname in this server.", Members),
        editable(perm::MANAGE_NICKNAMES, "Manage Nicknames", "Change lower-ranked members' nicknames.", Members),
        editable(perm::KICK_MEMBERS, "Kick Members", "Remove lower-ranked members from the server.", Members),
        editable(perm::BAN_MEMBERS, "Ban Members", "Ban/unban lower-ranked members and see the ban list.", Members),
        editable(perm::MODERATE_MEMBERS, "Time Out Members", "Time out lower-ranked members.", Members),
        editable(perm::READ_HISTORY, "Read Message History", "Load messages sent before joining the channel view.", Text),
        editable(perm::SEND_MESSAGES, "Send Messages", "Post in text channels.", Text),
        editable(perm::ATTACH_FILES, "Attach Files", "Upload files and images with messages.", Text),
        editable(perm::EMBED_LINKS, "Embed Links", "Links and GIFs in their messages show previews.", Text),
        editable(perm::MENTION_EVERYONE, "Mention @everyone, @here & All Roles", "Notify every member or any role in this channel, even roles not marked mentionable.", Text),
        editable(perm::ADD_REACTIONS, "Add Reactions", "React to messages with emojis.", Text),
        editable(perm::MANAGE_REACTIONS, "Manage Reactions", "Remove other members' reactions from messages.", Text),
        editable(perm::MANAGE_MESSAGES, "Manage Messages", "Delete other members' messages and ignore slowmode.", Text),
        editable(perm::CREATE_PUBLIC_THREADS, "Create Threads & Posts", "Start threads in text channels and create posts in forum channels.", Text),
        editable(perm::SEND_MESSAGES_IN_THREADS, "Send Messages in Threads", "Reply in active threads and forum posts.", Text),
        editable(perm::MANAGE_THREADS, "Manage Threads", "Rename, archive, lock, pin, delete, and apply moderated tags to any thread.", Text),
        editable(perm::CONNECT_VOICE, "Connect", "Join voice channels.", Voice),
        editable(perm::SPEAK, "Speak", "Talk in voice channels. Without it, others don't hear them.", Voice),
        editable(perm::USE_SOUNDBOARD, "Use Soundboard", "Play server soundboard clips in voice channels.", Voice),
        editable(perm::STREAM, "Stream", "Share the screen in voice channels.", Voice),
        editable(perm::CREATE_CLIP, "Create Clip", "Save server-side clips from clippable streams in voice channels.", Voice),
        editable(perm::MUTE_MEMBERS, "Mute Members", "Server-mute lower-ranked members in voice.", Voice),
        editable(perm::DEAFEN_MEMBERS, "Deafen Members", "Server-deafen lower-ranked members in voice.", Voice),
        editable(perm::MOVE_MEMBERS, "Move Members", "Move any member between voice channels, change any member's frequency, disconnect them from voice, or join full voice channels.", Voice),
    ]
};

/// The bits that make sense as a per-channel overwrite (everything that is
/// channel-scoped on the server).
pub const CHANNEL_OVERWRITE_BITS: u64 = perm::VIEW_CHANNEL
    | perm::READ_HISTORY
    | perm::SEND_MESSAGES
    | perm::ATTACH_FILES
    | perm::EMBED_LINKS
    | perm::MENTION_EVERYONE
    | perm::ADD_REACTIONS
    | perm::MANAGE_REACTIONS
    | perm::CREATE_PUBLIC_THREADS
    | perm::SEND_MESSAGES_IN_THREADS
    | perm::MANAGE_THREADS
    | perm::CONNECT_VOICE
    | perm::SPEAK
    | perm::USE_SOUNDBOARD
    | perm::STREAM
    | perm::CREATE_CLIP
    | perm::MUTE_MEMBERS
    | perm::DEAFEN_MEMBERS
    | perm::MOVE_MEMBERS
    | perm::MANAGE_CHANNELS
    | perm::MANAGE_MESSAGES
    | perm::MANAGE_ROLES;

/// [`EDITABLE_PERMISSIONS`] narrowed to [`CHANNEL_OVERWRITE_BITS`], in display order.
pub fn channel_overwrite_permissions() -> impl Iterator<Item = &'static EditablePermission> {
    EDITABLE_PERMISSIONS.iter().filter(|p| CHANNEL_OVERWRITE_BITS & p.bit != 0)
}

/// True when every bit of `bits` is set in `mask`.
pub fn has_bits(mask: u64, bits: u64) -> bool {
    mask & bits == bits
}

/// Set or clear one permission bit.
pub fn toggle_bit(mask: u64, bit: u64, on: bool) -> u64 {
    if on { mask | bit } else { mask & !bit }
}

/// OR of `everyone` + the member's assigned roles. ADMINISTRATOR expands to everything.
/// No role list (a legacy server that never sent one) is no permissions: the callers
/// then gate on ownership alone.
pub fn compute_effective_permissions(roles: &[Role], role_ids: &[i64]) -> u64 {
    if roles.is_empty() {
        return 0;
    }
    let of = |id: i64| roles.iter().find(|r| r.id == id).map_or(0, |r| r.permissions);
    let mut perms = roles.iter().find(|r| r.is_default).map_or(0, |r| r.permissions);
    for id in role_ids {
        perms |= of(*id);
    }
    if perms & perm::ADMINISTRATOR != 0 { perm::ALL } else { perms }
}

/// Hierarchy level = position of the member's highest role (0 with no roles). The owner
/// outranks everything: callers check ownership separately ([`Hierarchy`]).
pub fn member_level(roles: &[Role], role_ids: &[i64]) -> i32 {
    role_ids
        .iter()
        .map(|id| roles.iter().find(|r| r.id == *id).map_or(0, |r| r.position))
        .fold(0, i32::max)
}

/// The role at the member's level: their highest assigned role, or `everyone` with none.
/// Carries the "members can manage each other" flag.
pub fn highest_role<'a>(roles: &'a [Role], role_ids: &[i64]) -> Option<&'a Role> {
    let level = member_level(roles, role_ids);
    if level == 0 {
        return roles.iter().find(|r| r.is_default);
    }
    roles.iter().find(|r| r.position == level && role_ids.contains(&r.id))
}

/// Hierarchy context for moderation UI (`useHierarchy`): the local user's level, their
/// ownership, and whom they may act on. Buttons that act on another member show only
/// when `is_owner || level_of(target) < level`, mirroring the server's gate for kick /
/// ban / timeout / roles ([`Hierarchy::can_moderate`]). Nicknames and voice moderation
/// use [`Hierarchy::can_manage`], which also admits peers (same highest role with
/// "members can manage each other" on: permissions v3).
pub struct Hierarchy<'a> {
    local_uid: Uid,
    owner: Uid,
    roles: &'a [Role],
    members: Option<&'a HashMap<Uid, Member>>,
    pub is_owner: bool,
    pub level: i32,
    peer_flag: bool,
    /// Our own permissions, server-wide (ADMINISTRATOR: all of them).
    permissions: u64,
}

/// A role carrying `role_permissions` grants nothing beyond `mine`: the community's escalation
/// guard on a role given to a member (MEMBER_ROLES_UPDATE, `src/community/main.cpp`: "a role you
/// ADD must not carry permission bits you don't hold yourself"). ADMINISTRATOR holds every bit
/// (the community's `kAll`, wider than the client's [`perm::ALL`]).
pub fn grants_within(role_permissions: u64, mine: u64) -> bool {
    mine & perm::ADMINISTRATOR != 0 || role_permissions & !mine == 0
}

/// Whether the community lets someone of level `level` with permissions `mine` (the owner: any)
/// change a member's holding of `role` to `holds` (MEMBER_ROLES_UPDATE checks only the roles a
/// request changes): never the default role; one strictly below the actor's highest; and one it
/// gives, carrying no permission the actor lacks. Taking a role away needs no such check.
pub fn may_set_role(role: &Role, holds: bool, is_owner: bool, level: i32, mine: u64) -> bool {
    !role.is_default && (is_owner || (role.position < level && (!holds || grants_within(role.permissions, mine))))
}

impl<'a> Hierarchy<'a> {
    /// `owner`: the community's owner uid (0 = unknown). `members`: its loaded roster.
    pub fn new(local_uid: Uid, owner: Uid, roles: &'a [Role], members: Option<&'a HashMap<Uid, Member>>) -> Hierarchy<'a> {
        let is_owner = local_uid != 0 && owner != 0 && owner == local_uid;
        let my_roles: &[i64] = members
            .and_then(|m| if local_uid != 0 { m.get(&local_uid) } else { None })
            .map_or(&[], |m| &m.role_ids);
        Hierarchy {
            local_uid,
            owner,
            roles,
            members,
            is_owner,
            level: member_level(roles, my_roles),
            peer_flag: highest_role(roles, my_roles).is_some_and(|r| r.manage_each_other),
            permissions: compute_effective_permissions(roles, my_roles),
        }
    }

    /// The roles editor on a member holding `held`: the roles whose holding we may switch,
    /// each a role the community accepts the change of (audit 2, L-3): one they hold, to take
    /// away, below our highest; one they don't, to give, below our highest and with no
    /// permission we lack. (Our MANAGE_ROLES is the caller's check.)
    pub fn roles_to_toggle(&self, held: &[i64]) -> Vec<Role> {
        self.roles.iter().filter(|r| may_set_role(r, !held.contains(&r.id), self.is_owner, self.level, self.permissions)).cloned().collect()
    }

    /// We may give `role` to a member who lacks it.
    pub fn can_give_role(&self, role: &Role) -> bool {
        may_set_role(role, true, self.is_owner, self.level, self.permissions)
    }

    /// We may take `role` from a member who holds it.
    pub fn can_take_role(&self, role: &Role) -> bool {
        may_set_role(role, false, self.is_owner, self.level, self.permissions)
    }

    /// The level of a member in the loaded roster (0 when not loaded).
    pub fn level_of(&self, uid: Uid) -> i32 {
        let role_ids: &[i64] = self.members.and_then(|m| m.get(&uid)).map_or(&[], |m| &m.role_ids);
        member_level(self.roles, role_ids)
    }

    fn manages(&self, uid: Uid, theirs: i32) -> bool {
        // `uid === owner`: with no owner known (0) this is true only for uid 0.
        if uid == self.owner {
            return false;
        }
        if self.is_owner {
            return true;
        }
        if theirs < self.level {
            return true;
        }
        self.peer_flag && theirs == self.level && uid != self.local_uid
    }

    /// Nicknames and voice moderation: strictly lower-ranked members, and peers when the
    /// shared highest role allows it. Never the owner.
    pub fn can_manage(&self, uid: Uid) -> bool {
        self.manages(uid, self.level_of(uid))
    }

    /// `can_manage` for a member record held outside the roster (a search result for an
    /// offline member the sidebar never loaded).
    pub fn can_manage_record(&self, member: &Member) -> bool {
        self.manages(member.uid, member_level(self.roles, &member.role_ids))
    }

    /// Kick / ban / timeout / roles: the owner, or a strictly higher level. Never peers.
    pub fn can_moderate(&self, uid: Uid) -> bool {
        self.is_owner || self.level_of(uid) < self.level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(id: i64, position: i32, permissions: u64) -> Role {
        Role {
            id,
            name: format!("role{id}").into(),
            color: 0,
            position,
            permissions,
            is_default: position == 0,
            manage_each_other: false,
            member_count: 0,
            mentionable: false,
        }
    }

    fn member(uid: Uid, role_ids: &[i64]) -> Member {
        Member::for_test(uid, &format!("user{uid}"), "", true, role_ids)
    }

    /// Daily Gaming's shape: Admin (3) > Moderator (2) > Member (1) > everyone (0).
    fn roles() -> Vec<Role> {
        vec![
            role(30, 3, perm::ADMINISTRATOR),
            role(20, 2, perm::KICK_MEMBERS | perm::MANAGE_NICKNAMES | perm::MUTE_MEMBERS),
            role(10, 1, perm::ATTACH_FILES),
            role(1, 0, perm::VIEW_CHANNEL | perm::SEND_MESSAGES),
        ]
    }

    #[test]
    fn bits() {
        assert!(has_bits(perm::ALL, perm::SPEAK | perm::ADMINISTRATOR));
        assert!(has_bits(0b1110, 0b0110));
        assert!(!has_bits(0b1010, 0b0110));
        assert!(has_bits(5, 0), "no bits asked is always held");
        assert_eq!(toggle_bit(0, perm::STREAM, true), perm::STREAM);
        assert_eq!(toggle_bit(perm::STREAM | perm::SPEAK, perm::STREAM, false), perm::SPEAK);
        assert_eq!(toggle_bit(perm::SPEAK, perm::STREAM, false), perm::SPEAK);
        // Bits past 2^31 behave (the renderer needs BigInt for these).
        let high = 1u64 << 40;
        assert!(has_bits(toggle_bit(perm::SPEAK, high, true), high | perm::SPEAK));
    }

    #[test]
    fn effective_permissions_or_everyone_with_the_assigned_roles() {
        let roles = roles();
        let everyone = perm::VIEW_CHANNEL | perm::SEND_MESSAGES;
        assert_eq!(compute_effective_permissions(&roles, &[]), everyone);
        assert_eq!(compute_effective_permissions(&roles, &[10]), everyone | perm::ATTACH_FILES);
        assert_eq!(
            compute_effective_permissions(&roles, &[10, 20]),
            everyone | perm::ATTACH_FILES | perm::KICK_MEMBERS | perm::MANAGE_NICKNAMES | perm::MUTE_MEMBERS
        );
        // ADMINISTRATOR expands to everything.
        assert_eq!(compute_effective_permissions(&roles, &[30]), perm::ALL);
        // A role id the list no longer names contributes nothing.
        assert_eq!(compute_effective_permissions(&roles, &[999]), everyone);
        // A legacy server without roles: nothing (owner-only gating).
        assert_eq!(compute_effective_permissions(&[], &[10]), 0);
    }

    #[test]
    fn level_is_the_highest_assigned_role() {
        let roles = roles();
        assert_eq!(member_level(&roles, &[]), 0);
        assert_eq!(member_level(&roles, &[10]), 1);
        assert_eq!(member_level(&roles, &[10, 20]), 2);
        assert_eq!(member_level(&roles, &[999]), 0);
        assert_eq!(highest_role(&roles, &[]).unwrap().id, 1, "everyone with no roles");
        assert_eq!(highest_role(&roles, &[10, 20]).unwrap().id, 20);
        assert!(highest_role(&[], &[]).is_none());
    }

    #[test]
    fn hierarchy_is_strict_and_the_owner_is_untouchable() {
        let roles = roles();
        let members: HashMap<Uid, Member> = [
            member(1, &[]),        // the owner, no roles
            member(2, &[30]),      // admin
            member(3, &[20]),      // moderator
            member(4, &[20]),      // another moderator
            member(5, &[10]),      // member
            member(6, &[]),        // only everyone
        ]
        .into_iter()
        .map(|m| (m.uid, m))
        .collect();
        let h = |uid| Hierarchy::new(uid, 1, &roles, Some(&members));

        // The owner manages everyone but themselves, whatever their roles.
        let owner = h(1);
        assert!(owner.is_owner);
        assert_eq!(owner.level, 0);
        assert!(owner.can_manage(2) && owner.can_manage(6) && owner.can_moderate(2));
        assert!(!owner.can_manage(1));

        // A moderator: members and role-less people, not the admin, not the owner, not
        // a fellow moderator (no peer flag), not themselves.
        let moderator = h(3);
        assert!(!moderator.is_owner);
        assert_eq!(moderator.level, 2);
        assert!(moderator.can_manage(5) && moderator.can_manage(6));
        assert!(!moderator.can_manage(2));
        assert!(!moderator.can_manage(1), "never the owner, although the owner's level is 0");
        assert!(!moderator.can_manage(4));
        assert!(!moderator.can_manage(3));
        assert!(moderator.can_moderate(5) && !moderator.can_moderate(4));

        // ADMINISTRATOR never bypasses the hierarchy: the admin can't act on the owner.
        assert!(!h(2).can_manage(1));
        assert!(h(2).can_manage(3));

        // Two members who only hold `everyone` can't manage each other.
        assert!(!h(6).can_manage(5));
        let other = member(7, &[]);
        assert!(!h(6).can_manage_record(&other));
        // Someone not in the loaded roster counts as level 0.
        assert_eq!(moderator.level_of(424242), 0);
        assert!(moderator.can_manage(424242));
        // A record outside the roster is judged by its own roles.
        assert!(!moderator.can_manage_record(&member(8, &[30])));
        assert!(moderator.can_manage_record(&member(9, &[10])));
    }

    #[test]
    fn manage_each_other_admits_peers_for_the_light_actions_only() {
        let mut roles = roles();
        roles[1].manage_each_other = true; // Moderator
        let members: HashMap<Uid, Member> = [member(1, &[]), member(3, &[20]), member(4, &[20]), member(5, &[10, 20]), member(6, &[30])]
            .into_iter()
            .map(|m| (m.uid, m))
            .collect();
        let h = Hierarchy::new(3, 1, &roles, Some(&members));
        assert!(h.can_manage(4), "a peer: same highest role with the flag on");
        assert!(h.can_manage(5), "their highest role is Moderator too");
        assert!(!h.can_manage(3), "never themselves");
        assert!(!h.can_manage(6), "not someone higher");
        assert!(!h.can_manage(1), "not the owner");
        assert!(!h.can_moderate(4), "kick / ban / timeout / roles never work between peers");

        // The flag on `everyone` makes role-less members peers.
        let mut roles = self::roles();
        roles[3].manage_each_other = true;
        let members: HashMap<Uid, Member> =
            [member(6, &[]), member(7, &[]), member(5, &[10])].into_iter().map(|m| (m.uid, m)).collect();
        let h = Hierarchy::new(6, 1, &roles, Some(&members));
        assert!(h.can_manage(7));
        assert!(!h.can_manage(5));
        // A member of a higher role is not a peer of `everyone`'s holders, but manages them.
        assert!(Hierarchy::new(5, 1, &roles, Some(&members)).can_manage(6));
    }

    /// MEMBER_ROLES_UPDATE as the community runs it (`src/community/main.cpp`, read only): the
    /// actor's level and permissions (the owner: `INT32_MAX` and every bit; ADMINISTRATOR: every
    /// bit), then for every role the request adds or removes: not the default one, strictly below
    /// the actor; and every added one carrying no bit the actor lacks.
    fn community_accepts(roles: &[Role], actor: &[i64], is_owner: bool, current: &[i64], requested: &[i64]) -> bool {
        let level = if is_owner { i32::MAX } else { member_level(roles, actor) };
        let p = roles.iter().filter(|r| r.is_default || actor.contains(&r.id)).fold(0u64, |acc, r| acc | r.permissions);
        let mine = if is_owner || p & perm::ADMINISTRATOR != 0 { u64::MAX } else { p };
        let role = |id: &i64| roles.iter().find(|r| r.id == *id).unwrap();
        let added = requested.iter().filter(|id| !current.contains(id));
        let removed = current.iter().filter(|id| !requested.contains(id));
        for r in added.map(role) {
            if r.is_default || r.position >= level || r.permissions & !mine != 0 {
                return false;
            }
        }
        removed.map(role).all(|r| !r.is_default && r.position < level)
    }

    /// Audit 2, L-3: the roles editors offer exactly the changes the community accepts. Before,
    /// they offered every role below the actor's highest, also one carrying a permission the
    /// actor lacks, which the community refuses to give ("You can't assign a role that grants
    /// permissions you don't have"). Every role, held or not, for an actor of each kind.
    #[test]
    fn the_roles_editor_offers_exactly_what_the_community_accepts() {
        let roles = vec![
            role(40, 5, perm::ADMINISTRATOR),
            role(30, 4, perm::MANAGE_ROLES | perm::KICK_MEMBERS),
            role(25, 3, perm::MANAGE_ROLES),
            role(20, 2, perm::BAN_MEMBERS),
            role(15, 1, perm::KICK_MEMBERS | perm::ATTACH_FILES),
            role(1, 0, perm::VIEW_CHANNEL | perm::SEND_MESSAGES | perm::ATTACH_FILES),
        ];
        // (actor's roles, owner): a manager with kick only, one with MANAGE_ROLES alone, an
        // administrator, the owner holding nothing.
        let actors: [(&[i64], bool); 4] = [(&[30], false), (&[25, 15], false), (&[40], false), (&[], true)];
        let target = 9;
        let mut checked = 0;
        for (actor, is_owner) in actors {
            for held in [vec![], vec![20], vec![15, 20], vec![40], vec![30, 25, 20, 15]] {
                let members: HashMap<Uid, Member> = [member(6, actor), member(target, &held)].into_iter().map(|m| (m.uid, m)).collect();
                let h = Hierarchy::new(6, if is_owner { 6 } else { 1 }, &roles, Some(&members));
                let offered: Vec<i64> = h.roles_to_toggle(&held).iter().map(|r| r.id).collect();
                for r in &roles {
                    let toggled: Vec<i64> =
                        if held.contains(&r.id) { held.iter().copied().filter(|id| *id != r.id).collect() } else { held.iter().copied().chain([r.id]).collect() };
                    let accepts = community_accepts(&roles, actor, is_owner, &held, &toggled);
                    assert_eq!(
                        offered.contains(&r.id),
                        accepts,
                        "actor {actor:?} (owner {is_owner}), member holding {held:?}: role {} offered {} but the community {}",
                        r.id,
                        offered.contains(&r.id),
                        if accepts { "accepts it" } else { "refuses it" }
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 4 * 5 * 6);
        // The case the audit found: a manager without Ban gives a role carrying Ban (refused), and
        // takes it from a member who has it (accepted).
        let members: HashMap<Uid, Member> = [member(6, &[30]), member(9, &[20])].into_iter().map(|m| (m.uid, m)).collect();
        let h = Hierarchy::new(6, 1, &roles, Some(&members));
        let ban = roles.iter().find(|r| r.id == 20).unwrap();
        assert!(!h.can_give_role(ban) && h.can_take_role(ban));
        assert!(grants_within(perm::BAN_MEMBERS, perm::ADMINISTRATOR), "ADMINISTRATOR holds every bit");
        assert!(grants_within(1 << 60, perm::ADMINISTRATOR | perm::KICK_MEMBERS), "even one past the client's 53");
    }

    /// Audit 2, L-13 (PARITY 5.7): the model's `perm::*` bits are the wire's `Permission` values
    /// (`proto/messages.proto`, through the core's prost types), by name, both ways: every
    /// constant of `mod perm` (read from this file, so a new one is checked without editing the
    /// test) is the enum's `PERM_<NAME>` with the same value, and every bit the enum has is a
    /// constant here. A bit added, removed or moved on either side fails it.
    #[test]
    fn the_permission_bits_are_the_wires() {
        use decibell_core::net::proto::Permission;
        let source = include_str!("permissions.rs");
        let body = source.split("pub mod perm {").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("mod perm");
        let consts: Vec<(&str, u64)> = body
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("pub const ")?;
                let (name, rest) = rest.split_once(": u64 = ")?;
                let value = rest.trim_end_matches(';').trim();
                // `ALL` is the client's "every bit" (an expression), not a wire value.
                value.parse::<u64>().ok().map(|v| (name, v))
            })
            .collect();
        assert_eq!(consts.len(), 35, "the model's bits: {consts:?}");
        let mut wire_consts = 0usize;
        for (name, value) in &consts {
            if *value <= (1u64 << 30) {
                let wire = Permission::from_str_name(&format!("PERM_{name}")).unwrap_or_else(|| panic!("perm::{name} has no PERM_{name} on the wire"));
                assert_eq!(wire as i32 as u64, *value, "perm::{name} = {value}, the wire's PERM_{name} = {}", wire as i32);
                wire_consts += 1;
            }
        }
        let mut on_the_wire = 0;
        for bit in 0..31 {
            let value = 1i32 << bit;
            let Ok(wire) = Permission::try_from(value) else { continue };
            on_the_wire += 1;
            let name = wire.as_str_name().strip_prefix("PERM_").expect("PERM_ names");
            assert!(consts.contains(&(name, value as u64)), "the wire's {} = {value} has no perm::{name} = {value} in the model", wire.as_str_name());
        }
        assert_eq!(on_the_wire, wire_consts, "bits on the wire {on_the_wire}, in the model {wire_consts}");
        assert_eq!(Permission::try_from(0), Ok(Permission::PermNone));
    }

    #[test]
    fn the_overwrite_editor_lists_only_channel_scoped_bits() {
        let labels: Vec<_> = channel_overwrite_permissions().map(|p| p.label).collect();
        assert_eq!(
            labels,
            [
                "View Channel", "Manage Roles", "Manage Channels", "Read Message History", "Send Messages",
                "Attach Files", "Embed Links", "Mention @everyone, @here & All Roles", "Add Reactions", "Manage Reactions", "Manage Messages", "Create Threads & Posts", "Send Messages in Threads",
                "Manage Threads", "Connect", "Speak", "Use Soundboard", "Stream", "Create Clip", "Mute Members", "Deafen Members", "Move Members"
            ]
        );
        // Every editable bit is distinct.
        let all = EDITABLE_PERMISSIONS.iter().fold(0, |acc, p| {
            assert_eq!(acc & p.bit, 0);
            acc | p.bit
        });
        assert!(has_bits(perm::ALL, all));
    }
}
