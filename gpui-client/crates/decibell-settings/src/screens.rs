//! The Settings screens, drawn from [`crate::fixture`] (no network, no clock): `decibell-capture
//! --screen <name>` and `decibell --screen <name>`. Each is the signed-in shell with the window
//! open on a tab or a dialog over it. `settings-narrow` is meant to be captured 900 px wide
//! (`--size 900x800`): the sidebar folds into the icon rail.

use decibell_harness::Screen;
use decibell_ui::AssumeClientDecorations;
use gpui::{AnyView, App, AppContext as _, Window};

use crate::fixture::{self, Stage, UpdateCase};
use crate::tabs::TabId;

/// Captures render one frame on a clock that doesn't run: entrances show their end.
fn settle_motion_for_capture(cx: &mut App) {
    if cx.has_global::<AssumeClientDecorations>() {
        cx.set_reduce_motion(true);
    }
}

fn build(stage: Stage, cx: &mut App) -> AnyView {
    settle_motion_for_capture(cx);
    crate::init(cx);
    fixture::apply(stage, cx);
    cx.new(decibell_shell::Shell::new).into()
}

/// Settings → Audio scrolled so its "Input sensitivity" section is at the pane's top (at the default
/// text size).
const AUDIO_PROCESSING: u32 = 560;

macro_rules! screen {
    ($name:literal, $about:literal, $stage:expr) => {
        Screen { name: $name, about: $about, build: |_: &mut Window, cx: &mut App| build($stage, cx) }
    };
}

pub fn screens() -> Vec<Screen> {
    vec![
        screen!("settings-account", "Settings → Account: profile card, picture, username / password links, Log Out", Stage::Tab(TabId::Account)),
        screen!("settings-devices", "Settings → Devices: this device and three others, relative times on a fixed clock", Stage::Tab(TabId::Devices)),
        screen!("settings-appearance", "Settings → Appearance: the seven theme cards, text size, density, time format", Stage::Tab(TabId::Appearance)),
        screen!("settings-overlay", "Settings → Overlay: master toggle, live preview, monitor, Voice HUD, notifications, and style controls", Stage::Tab(TabId::Overlay)),
        screen!("settings-privacy", "Settings → Privacy: encryption on (fingerprint), the toggles, Show me as Away", Stage::Tab(TabId::Privacy)),
        screen!("settings-privacy-locked", "Settings → Privacy with the keys backed up but locked on this device", Stage::PrivacyLocked),
        screen!("settings-audio", "Settings → Audio: devices, voice activity with the meter, processing, stream audio", Stage::Tab(TabId::Audio)),
        screen!("settings-audio-processing", "Settings → Audio scrolled to input sensitivity and voice processing (Studio Mode, noise suppression, echo)", Stage::AudioScrolled(AUDIO_PROCESSING)),
        screen!("settings-audio-end", "Settings → Audio scrolled to its end (stream audio, spatial audio, the rest of the new controls)", Stage::AudioScrolled(u32::MAX)),
        screen!("settings-sounds", "Settings → Sounds: notification volume, per-sound toggles, preview, and custom sound files", Stage::Tab(TabId::Sounds)),
        screen!("settings-keybinds", "Settings → Keybinds: the portal's summary and four keybinds (an assignment, a mouse problem)", Stage::Tab(TabId::Keybinds)),
        screen!("settings-keybinds-recording", "Settings → Keybinds with the first row recording", Stage::KeybindsRecording),
        screen!("settings-network", "Settings → Network: downloads folder, 5 MB/s up, a custom 7.5 MB/s down", Stage::Tab(TabId::Network)),
        screen!("settings-codecs", "Settings → Codecs: the switches and the detected encoders / decoders", Stage::Tab(TabId::Codecs)),
        screen!("settings-system", "Settings → System: minimize to system tray and launch at startup", Stage::Tab(TabId::System)),
        screen!("settings-about", "Settings → About: version and the updater's status", Stage::Tab(TabId::About)),
        screen!("settings-narrow", "Settings → Privacy below 1024 px: the icon rail (capture at 900 wide)", Stage::Tab(TabId::Privacy)),
        screen!("passphrase-setup", "The passphrase dialog setting encryption up, over Settings → Privacy", Stage::PassphraseSetup),
        screen!("passphrase-unlock", "The passphrase dialog unlocking a backup, over Settings → Privacy", Stage::PassphraseUnlock),
        screen!("rename-modal", "Change username, over Settings → Account", Stage::Rename),
        screen!("password-modal", "Change password, over Settings → Account", Stage::Password),
        screen!("settings-about-up-to-date", "About: up to date (Check now)", Stage::About(UpdateCase::UpToDate)),
        screen!("settings-about-checking", "About: checking for updates", Stage::About(UpdateCase::Checking)),
        screen!("settings-about-available-notify", "About: a package manager's install learns of 0.9.5 (Open release page)", Stage::About(UpdateCase::AvailableNotify)),
        screen!("settings-about-available-preparing", "About: a self-updating install found 0.9.5", Stage::About(UpdateCase::AvailablePreparing)),
        screen!("settings-about-downloading", "About: downloading 0.9.5, 42 %", Stage::About(UpdateCase::Downloading)),
        screen!("settings-about-ready", "About: 0.9.5 downloaded (Restart)", Stage::About(UpdateCase::Ready)),
        screen!("settings-about-error", "About: the check failed (Try again)", Stage::About(UpdateCase::Error)),
        screen!("settings-about-disabled", "About: updates disabled (a development build)", Stage::About(UpdateCase::Disabled)),
    ]
}
