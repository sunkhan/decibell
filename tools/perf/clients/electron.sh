# Client hooks for scenarios.sh: the Electron client, built by electron-local.sh (isolated worktree, release addon with
# the local-central feature, electron-builder --linux dir) and run against the local test stack in the isolated
# profile ~/.cache/decibell-dev/electron-profile. Sourced by scenarios.sh; $PERF is tools/perf.
#
# The hook contract (every client file defines these; clients/gpui.sh is the native client's):
#   client_describe            one line: what is being measured (version, commit, build)
#   client_preflight           fail (non-zero) when the client cannot run: not built, stack down, no saved sign-in
#   client_launch              start the client; print its root pid on the last stdout line
#   client_ready               wait until signed in and showing the main layout with the community connected
#   client_goto_home           show Home; nothing in the window keeps keyboard focus
#   client_goto_channel S C    open text channel C of server S without giving anything keyboard focus
#   client_minimize            minimize the window the way a user would (here: the title bar's button); the content
#                              must end up hidden (no frames), as a covered window is on Windows
#   client_stop                quit the client; no process may be left
#   client_check               (optional) assert the running client is safe (here: local central, no live socket)
#   client_measure_args        extra measure.sh arguments (NUL-separated)
#   client_startup_argv        the launch command for startup.sh (NUL-separated argv)
#   client_startup_args        extra startup.sh arguments (NUL-separated): --absent, --ready-marker, ...
#   client_startup_prepare     (optional) put the client in the state every startup run begins from
#   client_guard_start DIR / client_guard_stop   (optional) background safety watch while startup.sh runs it
#   client_install_paths       lines "label<TAB>path": what install-size measures
#   client_scroll SECS PX_S HZ the scroll benchmark on the open channel: one JSON line (electron-scroll.mjs format)
#   client_screenshot OUT      (optional) a PNG of the window's content
#   client_facts PID           (optional) one JSON object stored with each result (display server, ...)
# The watch scenarios' hooks (optional; without client_voice_join / client_watch they refuse to run):
#   client_voice_profile       switch to the voice account's own profile (before client_preflight)
#   client_voice_join S C      unlock the E2EE keys if asked, mute + deafen, join voice channel C of server S
#   client_watch UID           watch UID's stream large; client_watch_too UID: watch another one as well
#   client_video_stats UID     one JSON line of the player's counters: received / decoded / presented / replaced /
#                              dropped (cumulative; null where the client has no such count), monotonicMs, codec,
#                              path, width, height
#   client_leave_voice         leave the voice channel

EL="$PERF/electron-local.sh"
EL_DEV_DIR="${DECIBELL_DEV_DIR:-$HOME/.cache/decibell-dev}"
EL_USER_DATA="$EL_DEV_DIR/electron-profile/user-data"   # every Chromium process carries --user-data-dir=<this>
EL_STATE="$EL_DEV_DIR/electron-local"
EL_PORT="${DECIBELL_EB_CDP_PORT:-9333}"

_el_stamp() { sed -n "s/^$1=//p" "$EL_STATE/build.env" 2>/dev/null | tail -1; }

client_describe() {
  local commit mode ver
  commit="$(_el_stamp EB_COMMIT)"; mode="$(_el_stamp EB_MODE)"
  ver="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' \
        "$EL_DEV_DIR/electron-baseline/electron-client/package.json" 2>/dev/null || echo '?')"
  echo "Electron client $ver @ ${commit:0:10}, $mode (electron-builder --linux dir: asar + unpacked addon, as shipped);" \
       "addon release + local-central; Electron $(_el_stamp EB_ELECTRON); no Sentry DSN / GIF key baked;" \
       "isolated profile + private session bus with a throwaway keyring (--password-store=gnome-libsecret)"
}

client_preflight() {
  [[ -f "$EL_STATE/build.env" ]] || { echo "electron: not built: $EL build" >&2; return 1; }
  python3 -I -c 'import socket; socket.create_connection(("127.0.0.1",18080),timeout=2).close()' 2>/dev/null \
    || { echo "electron: the local stack is down: tools/dev/local-stack.sh up" >&2; return 1; }
  "$EL" probe >/dev/null
  local saved='import json,sys; c=json.load(open(sys.argv[1])); sys.exit(0 if c.get("saved_login") or c.get("credentials") else 1)'
  if ! python3 -I -c "$saved" "$EL_USER_DATA/config.json" 2>/dev/null; then
    if [[ -n "${EL_VOICE:-}" ]]; then _el_voice_signin || return 1
    else echo "electron: no saved sign-in: $EL run && $EL signin" >&2; return 1; fi
  fi
}

client_launch() { "$EL" run --cdp-port "$EL_PORT" "${EL_LAUNCH_EXTRA[@]}" | tail -1; }

client_ready() {
  "$EL" wait-main 90 >/dev/null
  # Daily Gaming is the community the scenarios use; wait until its tile is connected (not "Connecting…").
  node "$PERF/electron-cdp.mjs" "$EL_PORT" wait-server "Daily Gaming" 60 >/dev/null
  "$EL" dismiss-banner >/dev/null
  "$EL" check
}

client_goto_home() { "$EL" home; }

# open-channel.mjs clicks with element.click(), which gives nothing focus; the state line shows activeElement.
client_goto_channel() { "$EL" open "$1" "$2" && "$EL" state; }

client_minimize() { "$EL" minimize; }

client_stop() { "$EL" stop; }
client_check() { "$EL" check; }

# The root's tree plus anything else carrying this profile (a reparented crashpad handler would).
client_measure_args() { printf '%s\0' --also-match "user-data-dir=$EL_USER_DATA"; }

# The launch command exactly as electron-local.sh run builds it, without a CDP port (the installed app starts
# without one). `electron-local.sh cmd` also runs the probe and starts the private bus + keyring first.
client_startup_argv() {
  local cmd; cmd="$("$EL" cmd)" || return 1
  eval "local a=($cmd)"
  printf '%s\0' "${a[@]}"
}

client_startup_args() { printf '%s\0' --absent "user-data-dir=$EL_USER_DATA"; }

# Every startup run begins from: saved sign-in, Home showing when it last quit.
client_startup_prepare() {
  client_launch >/dev/null
  client_ready >/dev/null
  client_goto_home >/dev/null
  sleep 1
  client_stop
}

# While startup.sh launches the client (each run signs in with the saved sign-in), kill any instance that opens a
# socket to the live central. Polls every second; costs nothing inside the client.
client_guard_start() {
  local dir="$1"
  (
    while :; do
      if ss -tunapH 2>/dev/null | grep -qF "178.104.131.247"; then
        for p in /proc/[0-9]*; do
          { tr '\0' ' ' <"$p/cmdline"; } 2>/dev/null | grep -qF -- "user-data-dir=$EL_USER_DATA" \
            && kill -KILL "${p#/proc/}" 2>/dev/null
        done
        echo "$(date -Iseconds) live central socket seen: killed" >>"$dir/guard.log"
      fi
      sleep 1
    done
  ) &
  EL_GUARD=$!
}
client_guard_stop() { if [[ -n "${EL_GUARD:-}" ]]; then kill "$EL_GUARD" 2>/dev/null; wait "$EL_GUARD" 2>/dev/null || true; fi; }

client_install_paths() {
  printf 'installed /opt/Decibell (%s; measured, never run)\t/opt/Decibell\n' \
    "$(pacman -Q decibell-bin 2>/dev/null || echo 'not from pacman')"
  printf 'this build (%s)\t%s\n' "$(_el_stamp EB_MODE)" "$(dirname "$(_el_stamp EB_BIN)")"
}

client_scroll() { node "$PERF/electron-scroll.mjs" "$EL_PORT" "$1" "$2" "$3"; }

client_screenshot() { "$EL" screenshot "$1"; }

client_facts() {
  python3 -B "$PERF/linux/scenario_util.py" display-server --pid "$1" \
    --desktop-file /usr/share/applications/decibell.desktop
}

# ---- voice (the watch-1 / watch-2 scenarios) ------------------------------------------------------------------------
# MLS voice needs E2EE keys: the watch scenarios run as perf3 (keys on the stack, passphrase below) in a second isolated
# profile, electron-profile-voice (electron-local.sh's DECIBELL_EB_PROFILE: same build, probe, private bus + keyring,
# pin and guards), so perf1's profile (the idle rows) is untouched. perf3 can't be in voice from two clients at once
# (one uid, one voice session): the GPUI client's run uses its own perf3 profile, one client after the other.
# Everything is driven over CDP (electron-voice.mjs) on the unmodified packaged client: element.click() on the real
# controls, the E2EE prompt's own input. Nothing is audible: scenarios.sh routes every audio stream of the client to a
# null sink (playback, and capture from its monitor: no microphone is opened), the process starts with Chromium's
# --mute-audio (the interface sounds are Web Audio), and the user panel's Mute + Deafen are on before the voice engine
# starts (the core keeps both for the engine it starts). The streams come from tools/perf/streambot.sh.

EL_VOICE_PASSPHRASE="${EL_VOICE_PASSPHRASE:-decibell-m3-test-passphrase}"
EL_VOICE_ACCOUNT=perf3
EL_LAUNCH_EXTRA=()
_el_voice() { node "$PERF/electron-voice.mjs" "$EL_PORT" "$@"; }

# Switch the hooks to the voice account and profile (called by scenarios.sh before client_preflight).
client_voice_profile() {
  export DECIBELL_EB_PROFILE=electron-profile-voice
  EL_USER_DATA="$EL_DEV_DIR/$DECIBELL_EB_PROFILE/user-data"
  EL_LAUNCH_EXTRA=(-- --mute-audio)
  EL_VOICE=1
}

# The voice profile signs in once (electron-local.sh signin: typed over CDP, central checked, restarted to prove the
# saved sign-in), muted like every voice launch.
_el_voice_signin() {
  echo "electron: signing the voice profile in as $EL_VOICE_ACCOUNT (saved sign-in)" >&2
  "$EL" run --cdp-port "$EL_PORT" -- --mute-audio >/dev/null || return 1
  "$EL" signin --user "$EL_VOICE_ACCOUNT" >&2 || { "$EL" stop >&2; return 1; }
  "$EL" stop >&2
}

# Unlock the E2EE keys if the prompt is up, mute + deafen, then join the voice channel (one JSON line).
client_voice_join() {
  local pid; pid="$("$EL" pid)" || return 1
  tr '\0' ' ' <"/proc/$pid/cmdline" | grep -q -- '--mute-audio' || { echo "electron: not started with --mute-audio" >&2; return 1; }
  _el_voice join "$1" "$2" "$EL_VOICE_PASSPHRASE" 90
}

# The first stream large ("Watch stream"); client_watch_too: back to the grid, "Watch too", then the first one's
# "Focus" again (it stays large, the second plays in the filmstrip; both decode).
client_watch() { _el_voice watch "$1" 60; }
client_watch_too() { _el_voice watch-too "$1" 60; }

# The player's counters (one JSON line: received / decoded / dropped cumulative; presented / replaced null: which
# drawn frames Chromium composited is not observable per stream).
client_video_stats() { _el_voice stats "$1"; }

client_leave_voice() { _el_voice leave; }

# ---- attachment playback (the media-play-* scenarios) ---------------------------------------------------------------
# The clip is posted by media-host.sh (the GPUI client's check, as perf2) before these run; this client (perf1, the
# isolated profile) opens the channel and plays it through Chromium's <video> (electron-media.mjs over CDP).
# MUTED twice: the process is started with Chromium's --mute-audio, and electron-media.mjs mutes the <video> element
# before it renders a sample. Nothing is audible.

_el_media() { node "$PERF/electron-media.mjs" "$EL_PORT" "$@"; }
client_media_describe() { echo "Chromium <video> in the packaged client (perf1), started with --mute-audio and the element muted over CDP before it plays"; }
# Launch muted, open the channel, find the card titled FILENAME: prints the root pid on the last line.
client_media_open() { # SERVER CHANNEL FILENAME
  local pid; pid="$("$EL" run --cdp-port "$EL_PORT" -- --mute-audio | tail -1)" || return 1
  [[ "$pid" =~ ^[0-9]+$ ]] || return 1
  client_ready >&2 || return 1
  client_goto_channel "$1" "$2" >&2 || return 1
  _el_media find "$3" 60 >&2 || return 1
  tr '\0' ' ' <"/proc/$pid/cmdline" | grep -q -- '--mute-audio' || { echo "electron: not started with --mute-audio" >&2; return 1; }
  echo "$pid"
}
client_media_play() { _el_media play "$1"; }
client_media_stats() { _el_media stats "$1"; }
client_media_restart() { _el_media restart; }
# Pause (the client has no control that closes a video's player) and give the mute setting back.
client_media_halt() { _el_media stop; }
# After the poster deleted the message: the card is gone (the JSON says whether a <video> element is left).
client_media_gone() { _el_media gone "$1" 30; }
