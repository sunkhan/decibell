//! The account's devices and the password change (`stores/devicesStore.ts`,
//! `features/settings/tabs/DevicesTab.tsx`, `ChangePasswordModal.tsx`,
//! `features/settings/deviceLabels.ts`; spec `2026-10-19-devices-and-password-design.md`).
//!
//! The renderer kept only a revision here (bumped by `devices_changed`) and the list in
//! the tab's own state; this store holds the list too, so the tab is a plain view of it,
//! and the sign-out and change-password flows' busy / error / confirming states. The
//! "last active 5 min ago" ticker is the open tab's own (a 60 s timer while it is shown).
//!
//! **Rhythm**: a load per open tab and per `devices_changed`, a flow step per click.
//! Settings → Devices, the change-password dialog and the main view's new sign-in banner observe it.

use decibell_core::api::devices::DeviceEntry;
use decibell_core::events::DevicePayload;
use gpui::{Context, SharedString};

pub const MIN_PASSWORD_CHARS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: i64,
    /// The OS name it reported (never the hostname).
    pub name: SharedString,
    /// "linux" | "windows" | "macos".
    pub platform: SharedString,
    pub app_version: SharedString,
    pub address: SharedString,
    pub signed_in_at: i64,
    pub last_active_at: i64,
    pub online: bool,
    /// This device.
    pub current: bool,
}

impl From<DeviceEntry> for Device {
    fn from(d: DeviceEntry) -> Self {
        Device {
            id: d.id,
            name: d.name.into(),
            platform: d.platform.into(),
            app_version: d.app_version.into(),
            address: d.address.into(),
            signed_in_at: d.signed_in_at,
            last_active_at: d.last_active_at,
            online: d.online,
            current: d.current,
        }
    }
}

impl From<&DevicePayload> for Device {
    fn from(d: &DevicePayload) -> Self {
        Device {
            id: d.id,
            name: d.name.clone().into(),
            platform: d.platform.clone().into(),
            app_version: d.app_version.clone().into(),
            address: d.address.clone().into(),
            signed_in_at: d.signed_in_at,
            last_active_at: d.last_active_at,
            online: d.online,
            current: d.current,
        }
    }
}

pub fn platform_label(platform: &str) -> &'static str {
    match platform {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" => "macOS",
        _ => "Unknown system",
    }
}

/// What the list and the new sign-in notice call a device: its OS name, else its platform.
pub fn device_title(name: &str, platform: &str) -> SharedString {
    if name.is_empty() { platform_label(platform).into() } else { name.to_string().into() }
}

/// New typed sign-ins on other devices since the banner was last dismissed (memory only: cleared
/// on dismiss and on sign-out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInNotice {
    pub latest: Device,
    pub count: u32,
    ids: Vec<i64>,
}

/// The banner's single-line text for `notice` (owner a1).
pub fn sign_in_notice_text(notice: &SignInNotice) -> SharedString {
    let title = device_title(&notice.latest.name, &notice.latest.platform);
    let place = [title.to_string(), notice.latest.address.to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if notice.count <= 1 {
        format!("New sign-in to your account: {place}. If this wasn't you, sign that device out and change your password.").into()
    } else {
        let count = crate::regional::Regional::get().group(u64::from(notice.count));
        format!("{count} new sign-ins to your account, the latest: {place}. If one wasn't you, sign it out and change your password.").into()
    }
}

/// The sign-out confirmation the tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirming {
    One(i64),
    AllOthers { count: usize },
}

/// The change-password dialog's state while open.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PasswordFlow {
    pub busy: bool,
    pub error: Option<SharedString>,
}

/// Check the three fields before anything is sent.
pub fn validate_password_change(current: &str, new: &str, repeat: &str) -> Result<(), SharedString> {
    if current.is_empty() {
        return Err("Enter your current password.".into());
    }
    // JS `length`: UTF-16 units.
    if new.encode_utf16().count() < MIN_PASSWORD_CHARS {
        return Err(format!("Your new password must be at least {MIN_PASSWORD_CHARS} characters.").into());
    }
    if new != repeat {
        return Err("The new passwords don't match.".into());
    }
    if new == current {
        return Err("That's already your password.".into());
    }
    Ok(())
}

#[derive(Default)]
pub struct Devices {
    /// Bumped by `devices_changed`: an open tab reloads.
    pub revision: u64,
    /// None until loaded.
    pub list: Option<Vec<Device>>,
    pub error: Option<SharedString>,
    pub busy: bool,
    pub confirming: Option<Confirming>,
    pub password: Option<PasswordFlow>,
    /// Unread typed sign-ins on other devices, shown in the top notice banner until dismissed.
    pub sign_in_notice: Option<SignInNotice>,
    /// The tab is open (a `devices_changed` then reloads at once).
    pub(crate) watching: usize,
}

impl Devices {
    pub fn current(&self) -> Option<&Device> {
        self.list.as_ref()?.iter().find(|d| d.current)
    }

    pub fn others(&self) -> impl Iterator<Item = &Device> {
        self.list.iter().flatten().filter(|d| !d.current)
    }

    pub(crate) fn bump(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        cx.notify();
    }

    /// The loaded list, or why it could not be loaded (the core's answer; screens seed it).
    ///
    /// A confirmation open for a device the new list no longer has (signed out from elsewhere
    /// while it was open) closes: it would name nobody and sign out an id that is gone (audit 2,
    /// A-3). Returns that device's title (from the list it was in) for the caller to say so. One
    /// for every other device follows the new count, and closes when none is left. Not while a
    /// sign-out of ours is out: its own answer ends the confirmation.
    pub fn set_list(&mut self, result: Result<Vec<Device>, SharedString>, cx: &mut Context<Self>) -> Option<SharedString> {
        let mut gone = None;
        match result {
            Ok(list) => {
                if !self.busy {
                    match self.confirming.clone() {
                        Some(Confirming::One(id)) if !list.iter().any(|d| d.id == id) => {
                            let was = self.list.iter().flatten().find(|d| d.id == id);
                            gone = Some(was.map_or_else(|| SharedString::new_static("That device"), |d| device_title(&d.name, &d.platform)));
                            self.confirming = None;
                        }
                        Some(Confirming::AllOthers { .. }) => {
                            let count = list.iter().filter(|d| !d.current).count();
                            self.confirming = (count > 0).then_some(Confirming::AllOthers { count });
                        }
                        _ => {}
                    }
                }
                self.list = Some(list);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
        gone
    }

    pub fn confirm(&mut self, confirming: Option<Confirming>, cx: &mut Context<Self>) {
        if self.confirming != confirming {
            self.confirming = confirming;
            cx.notify();
        }
    }

    pub(crate) fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if self.busy != busy {
            self.busy = busy;
            cx.notify();
        }
    }

    pub fn open_password(&mut self, cx: &mut Context<Self>) {
        self.password = Some(PasswordFlow::default());
        cx.notify();
    }

    pub fn close_password(&mut self, cx: &mut Context<Self>) {
        if self.password.as_ref().is_some_and(|p| !p.busy) {
            self.password = None;
            cx.notify();
        }
    }

    pub(crate) fn set_password(&mut self, flow: Option<PasswordFlow>, cx: &mut Context<Self>) {
        if self.password != flow {
            self.password = flow;
            cx.notify();
        }
    }

    pub fn note_sign_in(&mut self, device: Device, cx: &mut Context<Self>) {
        match &mut self.sign_in_notice {
            Some(notice) => {
                if notice.ids.contains(&device.id) {
                    return;
                }
                notice.ids.push(device.id);
                notice.count += 1;
                notice.latest = device;
            }
            None => {
                let id = device.id;
                self.sign_in_notice = Some(SignInNotice {
                    latest: device,
                    count: 1,
                    ids: vec![id],
                });
            }
        }
        cx.notify();
    }

    pub fn dismiss_sign_in_notice(&mut self, cx: &mut Context<Self>) {
        if self.sign_in_notice.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        let revision = self.revision;
        *self = Devices { revision, ..Default::default() };
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;

    fn device(id: i64, name: &str, current: bool) -> Device {
        Device {
            id,
            name: name.to_string().into(),
            platform: "linux".into(),
            app_version: "0.9.4".into(),
            address: "".into(),
            signed_in_at: 0,
            last_active_at: 0,
            online: true,
            current,
        }
    }

    /// A-3: the confirmation for a device that left the list meanwhile closes (and names it);
    /// one for a device still listed stays; "every other device" follows the count.
    #[gpui::test]
    fn a_confirmation_for_a_device_gone_meanwhile_closes(cx: &mut gpui::TestAppContext) {
        let devices = cx.new(|_| Devices::default());
        let gone = devices.update(cx, |d: &mut Devices, cx| {
            d.set_list(Ok(vec![device(1, "This PC", true), device(2, "Fedora Linux 41", false), device(3, "", false)]), cx);
            d.confirm(Some(Confirming::One(2)), cx);
            // Reloaded with device 2 still there: nothing changes.
            assert_eq!(d.set_list(Ok(vec![device(1, "This PC", true), device(2, "Fedora Linux 41", false), device(3, "", false)]), cx), None);
            assert_eq!(d.confirming, Some(Confirming::One(2)));
            // Signed out elsewhere: the list comes without it.
            d.set_list(Ok(vec![device(1, "This PC", true), device(3, "", false)]), cx)
        });
        assert_eq!(gone.as_deref(), Some("Fedora Linux 41"));
        devices.read_with(cx, |d, _| assert_eq!(d.confirming, None));
        devices.update(cx, |d, cx| {
            d.confirm(Some(Confirming::AllOthers { count: 2 }), cx);
            d.set_list(Ok(vec![device(1, "This PC", true), device(3, "", false)]), cx);
            assert_eq!(d.confirming, Some(Confirming::AllOthers { count: 1 }));
            d.set_list(Ok(vec![device(1, "This PC", true)]), cx);
            assert_eq!(d.confirming, None);
            // Our own sign-out in flight: its answer ends the confirmation, not the reload.
            d.set_list(Ok(vec![device(1, "This PC", true), device(4, "", false)]), cx);
            d.confirm(Some(Confirming::One(4)), cx);
            d.set_busy(true, cx);
            assert_eq!(d.set_list(Ok(vec![device(1, "This PC", true)]), cx), None);
            assert_eq!(d.confirming, Some(Confirming::One(4)));
        });
    }

    #[test]
    fn titles_and_password_checks() {
        assert_eq!(device_title("", "macos").as_ref(), "macOS");
        assert_eq!(device_title("Fedora Linux 41", "linux").as_ref(), "Fedora Linux 41");
        assert_eq!(device_title("", "beos").as_ref(), "Unknown system");
        assert_eq!(validate_password_change("", "x", "x").unwrap_err().as_ref(), "Enter your current password.");
        assert_eq!(
            validate_password_change("old", "short", "short").unwrap_err().as_ref(),
            "Your new password must be at least 8 characters."
        );
        assert_eq!(validate_password_change("old", "longer-one", "longer-two").unwrap_err().as_ref(), "The new passwords don't match.");
        assert_eq!(validate_password_change("same-pass", "same-pass", "same-pass").unwrap_err().as_ref(), "That's already your password.");
        assert!(validate_password_change("old-pass", "new-pass!", "new-pass!").is_ok());
    }

    #[gpui::test]
    fn sign_in_notice_dedupes_counts_and_formats(cx: &mut gpui::TestAppContext) {
        let devices = cx.new(|_| Devices::default());
        let mut first = device(10, "", false);
        first.platform = "windows".into();
        first.address = "203.0.113.4".into();
        let mut second = device(11, "Fedora Linux 41", false);
        second.address = "".into();

        devices.update(cx, |d: &mut Devices, cx| {
            // Empty address: no trailing separator.
            d.note_sign_in(second.clone(), cx);
            let notice = d.sign_in_notice.as_ref().expect("notice");
            assert_eq!(notice.count, 1);
            assert_eq!(
                sign_in_notice_text(notice).as_ref(),
                "New sign-in to your account: Fedora Linux 41. If this wasn't you, sign that device out and change your password."
            );

            // Same device id again: ignored.
            d.note_sign_in(second.clone(), cx);
            assert_eq!(d.sign_in_notice.as_ref().expect("notice").count, 1);

            // Second distinct device: count 2, latest updated, plural wording.
            d.note_sign_in(first.clone(), cx);
            let notice = d.sign_in_notice.as_ref().expect("notice");
            assert_eq!(notice.count, 2);
            assert_eq!(notice.latest.id, 10);
            assert_eq!(
                sign_in_notice_text(notice).as_ref(),
                "2 new sign-ins to your account, the latest: Windows · 203.0.113.4. If one wasn't you, sign it out and change your password."
            );

            // Duplicate of an earlier device id: still ignored.
            d.note_sign_in(second.clone(), cx);
            assert_eq!(d.sign_in_notice.as_ref().expect("notice").count, 2);
            assert_eq!(d.sign_in_notice.as_ref().expect("notice").latest.id, 10);

            // Dismiss clears; a later sign-in starts fresh at 1.
            d.dismiss_sign_in_notice(cx);
            assert!(d.sign_in_notice.is_none());
            d.note_sign_in(first, cx);
            let notice = d.sign_in_notice.as_ref().expect("notice");
            assert_eq!(notice.count, 1);
            assert_eq!(
                sign_in_notice_text(notice).as_ref(),
                "New sign-in to your account: Windows · 203.0.113.4. If this wasn't you, sign that device out and change your password."
            );
        });
    }
}
