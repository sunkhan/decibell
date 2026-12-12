//! Model-aware widgets every feature uses (`gpui-client/CONVENTIONS.md`, "Shell"):
//!
//! - [`Watch`]: keeps a cached view in step with exactly the stores it reads (docs/model.md §4).
//! - [`UserAvatar`]: picture or letter, the presence interest while drawn, the status dot.
//! - [`display_name`] / [`user_name`]: the names people see (nicknames, renames, "Unknown user").
//! - [`StatusMessageText`], [`presence_of`], [`status_message_of`]: statuses as the renderer reads them.
//! - [`open_user_menu`] / [`open_profile_beside`]: the user menu and profile popup requests.

pub mod image_cache;
pub mod open;
pub mod person;
pub mod watch;

pub use image_cache::{
    BoundedImageCache, DEFAULT_IMAGE_CACHE_BYTES, DEFAULT_IMAGE_CACHE_CAPACITY, evict_cached_image, shared_image_cache,
};
pub use decibell_model::stores::overlays::PopupSide;
pub use open::{BoundsCell, open_profile_at, open_profile_beside, open_profile_beside_panel, open_user_menu};
pub use person::{
    ActivityBadge, ActivityCard, ActivityLine, AvatarDot, NicknameWatch, StatusMessageText, StreamingBadge,
    StreamingLine, UNKNOWN_USER, UserAvatar, activities_of, activity_glyph, activity_icon, activity_of, display_name,
    dot_presence, format_activity_duration, highest_role_color, is_streaming, member_role_color, now_unix_secs,
    person_name_color, presence_of, role_color, status_line, status_message_of, user_name, want_member,
};
pub use watch::Watch;
