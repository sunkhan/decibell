//! Curated static table of popular PC game executables + helper/system-process exclusions.
//!
//! Used as a fallback alongside Steam library discovery (for non-Steam launchers such as
//! Riot, Battle.net, Epic, Minecraft, Roblox, GOG, EA, Ubisoft, Hoyoverse, standalone games)
//! and for filtering noisy background/system executables out of the "Add Game" picker.

/// Normalize an executable filename or path into a lowercase comparison key without `.exe` / arch suffixes.
pub fn normalize_exe_key(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    let base = base.strip_suffix(".x86_64").unwrap_or(base);
    let base = base.strip_suffix(".x64").unwrap_or(base);
    let base = base.strip_suffix(".bin").unwrap_or(base);
    base.to_string()
}

/// Curated non-Steam / popular PC games keyed by normalized `exe_key`.
const KNOWN_GAMES: &[(&str, &str)] = &[
    // Riot Games
    ("valorant-win64-shipping", "VALORANT"),
    ("league of legends", "League of Legends"),
    ("leagueclientux", "League of Legends"),
    // Epic / Unreal / Battle Royale
    ("fortniteclient-win64-shipping", "Fortnite"),
    ("rocketleague", "Rocket League"),
    ("r5apex", "Apex Legends"),
    ("r5apex_dx12", "Apex Legends"),
    ("tslgame", "PUBG: BATTLEGROUNDS"),
    ("fallguys_client_game", "Fall Guys"),
    // Battle.net / Blizzard / Activision
    ("overwatch", "Overwatch 2"),
    ("wow", "World of Warcraft"),
    ("wowclassic", "World of Warcraft Classic"),
    ("diablo iv", "Diablo IV"),
    ("diablo iii64", "Diablo III"),
    ("d2r", "Diablo II: Resurrected"),
    ("hearthstone", "Hearthstone"),
    ("sc2_x64", "StarCraft II"),
    ("heroesofthestorm_x64", "Heroes of the Storm"),
    ("cod", "Call of Duty"),
    ("blackops6", "Call of Duty: Black Ops 6"),
    // Valve / Source / Source 2
    ("cs2", "Counter-Strike 2"),
    ("csgo", "Counter-Strike 2"),
    ("dota2", "Dota 2"),
    ("tf_win64", "Team Fortress 2"),
    ("hl2", "Half-Life 2"),
    ("left4dead2", "Left 4 Dead 2"),
    ("portal2", "Portal 2"),
    ("deadlock", "Deadlock"),
    ("gmod", "Garry's Mod"),
    // Sandbox / Survival / Crafting
    ("minecraft.windows", "Minecraft"),
    ("robloxplayerbeta", "Roblox"),
    ("terraria", "Terraria"),
    ("stardew valley", "Stardew Valley"),
    ("stardewmoddingapi", "Stardew Valley"),
    ("factorio", "Factorio"),
    ("valheim", "Valheim"),
    ("rustclient", "Rust"),
    ("subnautica", "Subnautica"),
    ("palworld-win64-shipping", "Palworld"),
    ("satisfactory-win64-shipping", "Satisfactory"),
    ("factorygame-win64-shipping", "Satisfactory"),
    ("enshrouded", "Enshrouded"),
    ("vrising", "V Rising"),
    ("rimworldwin64", "RimWorld"),
    ("rimworldlinux", "RimWorld"),
    ("dontstarve_steam_x64", "Don't Starve Together"),
    ("projectzomboid64", "Project Zomboid"),
    ("vintage story", "Vintage Story"),
    ("vintagestory", "Vintage Story"),
    // RPG / Singleplayer / Action
    ("eldenring", "ELDEN RING"),
    ("eldenring_nightreign", "ELDEN RING NIGHTREIGN"),
    ("sekiro", "Sekiro: Shadows Die Twice"),
    ("darksoulsiii", "Dark Souls III"),
    ("armoredcore6", "ARMORED CORE VI"),
    ("cyberpunk2077", "Cyberpunk 2077"),
    ("witcher3", "The Witcher 3: Wild Hunt"),
    ("bg3", "Baldur's Gate 3"),
    ("bg3_dx11", "Baldur's Gate 3"),
    ("skyrimse", "The Elder Scrolls V: Skyrim"),
    ("fallout4", "Fallout 4"),
    ("starfield", "Starfield"),
    ("rdr2", "Red Dead Redemption 2"),
    ("gta5", "Grand Theft Auto V"),
    ("gta5_enhanced", "Grand Theft Auto V"),
    ("fivem_gtaprocess", "FiveM"),
    ("monsterhunterworld", "Monster Hunter: World"),
    ("monsterhunterrise", "Monster Hunter Rise"),
    ("monsterhunterwilds", "Monster Hunter Wilds"),
    ("hades", "Hades"),
    ("hades2", "Hades II"),
    ("hollow_knight", "Hollow Knight"),
    ("celeste", "Celeste"),
    ("deadcells", "Dead Cells"),
    ("slaythespire", "Slay the Spire"),
    ("balatro", "Balatro"),
    ("helldivers2", "HELLDIVERS 2"),
    ("pathofexile", "Path of Exile"),
    ("pathofexilesteam", "Path of Exile"),
    ("pathofexile2", "Path of Exile 2"),
    ("pathofexile2steam", "Path of Exile 2"),
    ("warframe.x64", "Warframe"),
    ("destiny2", "Destiny 2"),
    ("ffxiv_dx11", "FINAL FANTASY XIV"),
    ("gw2-64", "Guild Wars 2"),
    ("eso64", "The Elder Scrolls Online"),
    ("runelite", "Old School RuneScape"),
    ("osclient", "Old School RuneScape"),
    ("albion-online", "Albion Online"),
    ("blackdesert64", "Black Desert"),
    ("lostark", "Lost Ark"),
    ("maplestory", "MapleStory"),
    // Tactical / Sim / Extraction / Competitive
    ("escapefromtarkov", "Escape from Tarkov"),
    ("starcitizen", "Star Citizen"),
    ("rainbowsix", "Tom Clancy's Rainbow Six Siege"),
    ("rainbowsix_vulkan", "Tom Clancy's Rainbow Six Siege"),
    ("rainbowsix_be", "Tom Clancy's Rainbow Six Siege"),
    ("huntgame", "Hunt: Showdown 1896"),
    ("thefinals", "THE FINALS"),
    ("discovery", "THE FINALS"),
    ("marvel-win64-shipping", "Marvel Rivals"),
    ("bf2042", "Battlefield 2042"),
    ("bfv", "Battlefield V"),
    ("bf1", "Battlefield 1"),
    ("squadgame", "Squad"),
    ("arma3_x64", "Arma 3"),
    ("dayz_x64", "DayZ"),
    ("aces", "War Thunder"),
    ("worldoftanks", "World of Tanks"),
    ("worldofwarships64", "World of Warships"),
    ("flightsimulator", "Microsoft Flight Simulator"),
    ("flightsimulator2024", "Microsoft Flight Simulator 2024"),
    ("dcs", "DCS World"),
    ("iracingsim64dx11", "iRacing"),
    ("acs", "Assetto Corsa"),
    ("ac2-win64-shipping", "Assetto Corsa Competizione"),
    ("forzahorizon5", "Forza Horizon 5"),
    ("eurotrucks2", "Euro Truck Simulator 2"),
    ("amtrucks", "American Truck Simulator"),
    ("beamng.drive.x64", "BeamNG.drive"),
    // Hoyoverse / Gacha / Rhythm / Indie MP
    ("genshinimpact", "Genshin Impact"),
    ("yuanshen", "Genshin Impact"),
    ("starrail", "Honkai: Star Rail"),
    ("zenlesszonezero", "Zenless Zone Zero"),
    ("client-win64-shipping", "Wuthering Waves"),
    ("osu!", "osu!"),
    ("among us", "Among Us"),
    ("lethal company", "Lethal Company"),
    ("content warning", "Content Warning"),
    ("phasmophobia", "Phasmophobia"),
    ("repo", "R.E.P.O."),
    ("peak", "PEAK"),
    ("deep rock galactic", "Deep Rock Galactic"),
    ("fsd-win64-shipping", "Deep Rock Galactic"),
    ("seaofthieves", "Sea of Thieves"),
    ("sotgame", "Sea of Thieves"),
    ("deadbydaylight-win64-shipping", "Dead by Daylight"),
    ("civilizationvi", "Sid Meier's Civilization VI"),
    ("civ7_win64_dx12_finalrelease", "Sid Meier's Civilization VII"),
    ("stellaris", "Stellaris"),
    ("hoi4", "Hearts of Iron IV"),
    ("eu4", "Europa Universalis IV"),
    ("ck3", "Crusader Kings III"),
    ("victoria3", "Victoria 3"),
    ("cities2", "Cities: Skylines II"),
    ("kerbalspaceprogram", "Kerbal Space Program"),
    ("fc25", "EA SPORTS FC 25"),
    ("fc26", "EA SPORTS FC 26"),
    ("streetfighter6", "Street Fighter 6"),
    ("polaris-win64-shipping", "TEKKEN 8"),
    ("ggst-win64-shipping", "Guilty Gear -Strive-"),
    ("brawlhalla", "Brawlhalla"),
    ("vrchat", "VRChat"),
    ("geometrydash", "Geometry Dash"),
];

pub fn lookup_known_game(exe_key: &str) -> Option<&'static str> {
    KNOWN_GAMES
        .iter()
        .find(|(k, _)| *k == exe_key)
        .map(|(_, name)| *name)
}

/// Executables that should NEVER be matched as a game (anti-cheat services, crash handlers,
/// Steam/Wine helpers, OS system processes) even if they sit inside a Steam game folder.
pub fn is_ignored_helper_exe(exe_key: &str) -> bool {
    if exe_key.is_empty() {
        return true;
    }
    const EXACT: &[&str] = &[
        "system",
        "idle",
        "registry",
        "smss",
        "csrss",
        "wininit",
        "winlogon",
        "services",
        "lsass",
        "svchost",
        "dwm",
        "explorer",
        "taskhostw",
        "sihost",
        "ctfmon",
        "conhost",
        "cmd",
        "powershell",
        "pwsh",
        "windowsterminal",
        "runtimebroker",
        "searchhost",
        "startmenuexperiencehost",
        "shellexperiencehost",
        "textinputhost",
        "applicationframehost",
        "spoolsv",
        "fontdrvhost",
        "audiodg",
        "dllhost",
        "wmiprvse",
        "msiexec",
        "trustedinstaller",
        "tiworker",
        "msmpeng",
        "securityhealthsystray",
        "tabtip",
        "decibell",
        "decibell-app",
        "steam",
        "steamservice",
        "steamwebhelper",
        "steamerrorreporter",
        "gameoverlayui",
        "epicgameslauncher",
        "epicwebhelper",
        "battle.net",
        "agent",
        "riotclientservices",
        "riotclientux",
        "riotclientuxrender",
        "vgc",
        "vgtray",
        "eadesktop",
        "eabackgroundservice",
        "upc",
        "ubisoftgamelauncher",
        "galaxyclient",
        "wineserver",
        "wine-preloader",
        "wine64-preloader",
        "plugplay",
        "rpcss",
        "start",
        "conhost",
        "tabtip",
        "pressure-vessel-adverb",
        "reaper",
        "bwrap",
        "srt-bwrap",
        "pv-adverb",
        "systemd",
        "dbus-daemon",
        "dbus-broker",
        "pipewire",
        "wireplumber",
        "pulseaudio",
        "xdg-desktop-portal",
        "bash",
        "zsh",
        "fish",
        "sh",
        "dash",
        "env",
        "python",
        "python3",
        "node",
        // macOS system daemons & Steam/launcher helpers
        "launchd",
        "cfprefsd",
        "distnoted",
        "lsd",
        "tccd",
        "trustd",
        "securityd",
        "coreaudiod",
        "coreservicesd",
        "mds",
        "mds_stores",
        "mdworker",
        "mdworker_shared",
        "bird",
        "cloudd",
        "nsurlsessiond",
        "usernoted",
        "pboard",
        "universalcontrol",
        "sharingd",
        "bluetoothd",
        "rapportd",
        "siri",
        "sirincservice",
        "assistantd",
        "runningboardd",
        "backboardd",
        "chronod",
        "xpcproxy",
        "steam_osx",
        "ipcserver",
    ];
    if EXACT.contains(&exe_key) {
        return true;
    }
    const SUBSTRINGS: &[&str] = &[
        "crashhandler",
        "crashreporter",
        "crashpad",
        "easyanticheat",
        "battleye",
        "beservice",
        "vcredist",
        "dxsetup",
        "ueprereq",
        "ue4prereq",
        "unins000",
        "uninstall",
        "updater",
        "launcherhelper",
        "cefprocess",
        "webhelper",
    ];
    SUBSTRINGS.iter().any(|s| exe_key.contains(s))
}

/// Additional OS shell / overlay / desktop-chrome executables that may own a visible
/// top-level window on Windows or Linux but should not clutter Settings → Activity's
/// "Add Game" picker.
pub fn is_ignored_picker_app(exe_key: &str) -> bool {
    if is_ignored_helper_exe(exe_key) {
        return true;
    }
    const PICKER_IGNORE: &[&str] = &[
        "systemsettings",
        "lockapp",
        "widgets",
        "widgetboard",
        "phoneexperiencehost",
        "msedgewebview2",
        "nvidia overlay",
        "nvcontainer",
        "nvdisplay.container",
        "radeonsoftware",
        "rtss",
        "msiafterburner",
        "taskmgr",
        "snippingtool",
        "screenclippinghost",
        "crossdeviceresume",
        "gamebar",
        "gamebarftserver",
        "xboxgamebar",
        "plasmashell",
        "gnome-shell",
        "kwin_wayland",
        "kwin_x11",
        "waybar",
        "mako",
        "dunst",
        "swaync",
        // macOS desktop shell & system chrome
        "finder",
        "dock",
        "windowserver",
        "controlcenter",
        "notificationcenter",
        "spotlight",
        "loginwindow",
        "systemuiserver",
        "system settings",
        "system preferences",
        "activity monitor",
        "screencaptureui",
        "screenshot",
        "universalaccessd",
        "wallpaperagent",
        "corelocationagent",
        "airplayuiagent",
        "textinputmenuagent",
        "textinputswitcher",
        "talagent",
        "coreservicesuiagent",
        "usereventagent",
        "axvisualsupportagent",
        "viewbridgeauxiliary",
        "open and save panel service",
    ];
    PICKER_IGNORE.contains(&exe_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_exe_keys_across_platforms() {
        assert_eq!(normalize_exe_key(r"D:\Games\EldenRing\eldenring.exe"), "eldenring");
        assert_eq!(normalize_exe_key("/home/user/games/Hollow_Knight.x86_64"), "hollow_knight");
        assert_eq!(normalize_exe_key("Valorant-Win64-Shipping.EXE"), "valorant-win64-shipping");
    }

    #[test]
    fn looks_up_known_games_and_ignores_helpers() {
        assert_eq!(lookup_known_game("eldenring"), Some("ELDEN RING"));
        assert_eq!(lookup_known_game("valorant-win64-shipping"), Some("VALORANT"));
        assert!(is_ignored_helper_exe("unitycrashhandler64"));
        assert!(is_ignored_helper_exe("easyanticheat_eos"));
        assert!(is_ignored_helper_exe("svchost"));
        assert!(!is_ignored_helper_exe("eldenring"));
    }
}
