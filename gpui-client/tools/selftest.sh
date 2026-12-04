#!/usr/bin/env bash
# Run self-tests one at a time on this machine, each in its own process with a fresh profile.
#
#   tools/selftest.sh [--private-display|--real-display] [--bin <decibell>] [--keep-logs <dir>] <name>...
#   tools/selftest.sh [--private-display|--real-display] [--bin <decibell>] [--keep-logs <dir>] --all
#   (names as `--selftest list` prints; --all: every self-test, once)
#
# Why a wrapper: a self-test drives a real window. Two test windows open at once take each other's focus and
# pointer, and frame counts, clicks, typing and drags then fail at random (2026-11-27: `input-typing`,
# `kit-idle`, `idle-frames`, `themes` each failed and passed on alternate runs while five agents tested side by
# side). So every self-test on the machine goes through one lock, taken per test: other sessions' tests run
# between yours. The lock holds whatever the display: the tests share the stack's accounts and the sound server.
#
# Where the windows open. On the desktop (`--real-display`, the default) the owner sees them, his pointer and
# focus disturb what they measure (INCONCLUSIVE), and a locked or sleeping screen delivers no frames (every
# drawing test fails). `--private-display` (or DECIBELL_SELFTEST_DISPLAY=private in the environment, the
# agents' default: set it once) runs them on a compositor of the run's own instead:
#   - `kwin_wayland --virtual`: it renders to memory, with no outputs and no input devices of the machine's;
#     one 1920 x 1080 output at scale DECIBELL_SELFTEST_SCALE (1), a socket of the run's own
#     (`wl-decibell-st-<pid>`: two runs coexist), no lock screen, no global shortcuts, no Xwayland;
#   - under a D-Bus daemon of its own (`dbus-run-session` with a configuration that activates nothing, so KWin
#     is alone on it: no portal, notification or file service starts there) and with XDG_CONFIG_HOME,
#     _DATA_HOME, _CACHE_HOME and _STATE_HOME in the run's scratch directory, so it reads and writes no file of
#     the desktop's (a KWin started without that adds its virtual output to ~/.config/kwinoutputconfig.json);
#   - stopped by its process group (its own session: setsid) at the end and on every exit path (a trap),
#     never by name.
# The tests' apps get WAYLAND_DISPLAY of that socket and no DISPLAY; they keep the session's D-Bus, as on the
# desktop (the tests give their apps private buses, portals and keyrings themselves where it matters), and
# DECIBELL_KWIN_BUS hands `tools/perf/winctl.sh` (focus, activation, minimise, unfocus) the private KWin's bus.
# Nothing touches the owner's session bus, KWin, outputs or input devices; nothing is drawn on his screen.
# The tests that need the desktop itself (REAL_DISPLAY below, each with why) run on the real display even
# then; `--all` runs them there and the rest on the private compositor. The resource measurements
# (`tools/perf`, the quiet-desktop run) are not self-tests and stay on the real desktop.
#
# The binary defaults to this tree's `target/release/decibell` (a `dev-local` release build; the headless
# client beside it must be current: HANDOFF "Self-tests need the headless client"). DECIBELL_CENTRAL defaults
# to the local stack. Exit status: 0 when every test passed; a test that printed SKIP (a missing fixture or
# helper) is reported as SKIP, one that printed INCONCLUSIVE (it could not
# measure: the desktop disturbed every try) as INCONCLUSIVE, and either fails the run.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bin="$here/../target/release/decibell"
logs=
all=0
display=${DECIBELL_SELFTEST_DISPLAY:-real}
while [ $# -gt 0 ]; do
  case "$1" in
    --bin) bin=$2; shift 2 ;;
    --keep-logs) logs=$2; shift 2 ;;
    --all) all=1; shift ;;
    --private-display) display=private; shift ;;
    --real-display) display=real; shift ;;
    -h|--help) sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) break ;;
  esac
done
case "$display" in real|private) ;; *) echo "selftest.sh: DECIBELL_SELFTEST_DISPLAY is real or private, not $display" >&2; exit 1 ;; esac

# The tests that need the desktop itself, and why: they run on the real display in a private-display run.
REAL_DISPLAY=(
  content-copy-image    # the Wayland clipboard and the X11 one (an X client reads it): the desktop's Xwayland
  composer-paste-image  # an image on the X11 clipboard (the desktop's Xwayland)
  chat-geometry         # its children run on X11 at GPUI_X11_SCALE_FACTOR 1 / 1.25 / 1.5 / 2: an X server
  video-two             # a 120 fps stream reaches a frame per picture only on a display of 120 Hz or more (60 here)
  settings-keybinds-record  # the core's hotkey listener is X11's here (the desktop's Xwayland): no Keybinds tab without
  window-state          # its X11 phase (the desktop's Xwayland)
  attention             # KWin gives the asking window the focus unless the focused window was used (a key or a
                        #   button) more recently: no window on the private display ever is (no input devices)
)
# Not here any more (audit 2, L-2): `people-profile` and `invite-manage-live` took WAYLAND_DISPLAY away
# from their app for the X11 clipboard, which on the private display (no X server) left GPUI with no
# display at all (headless, nothing drawn); where there is no X server they stay on Wayland. Nor
# `avatar-letter-while-decoding` (L-8): it sampled the avatar's last face after each frame and missed the
# letter when two frames came between two samples; it reads every render's face now. Nor `media-keys`
# (L-11): at the fullscreen switch GPUI takes the platform's pointer (the desktop's, wherever its owner left
# it; none here), and the test now checks the controls against that pointer.
needs_real() { local t; for t in "${REAL_DISPLAY[@]}"; do [ "$t" = "$1" ] && return 0; done; return 1; }
[ -x "$bin" ] || { echo "selftest.sh: no binary at $bin" >&2; exit 1; }
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
if [ "$all" = 1 ]; then
  # `--selftest list` prints "name   what it checks" per line: the name is the first word, never the line
  # (2026-11-29: a full run fed whole lines in and ran every word of every description as a test).
  # The three left out are children other tests start themselves.
  listdir=$(mktemp -d "${XDG_CACHE_HOME:-$HOME/.cache}/decibell-dev/selftest-list.XXXXXX")
  set -- $(DECIBELL_USER_DATA_DIR=$listdir "$bin" --selftest list 2>/dev/null | awk '{print $1}' \
    | grep -vE '^(content-copy-image-child|regional-read|chat-geometry-child)$')
  rm -rf "$listdir"
  echo "selftest.sh: every self-test: $# names"
fi
[ $# -gt 0 ] || { sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }

cache=${XDG_CACHE_HOME:-$HOME/.cache}/decibell-dev
lock=$cache/selftest.lock
work=$cache/scratch/selftest-$$
mkdir -p "$work"
[ -z "$logs" ] || mkdir -p "$logs"
export DECIBELL_CENTRAL=${DECIBELL_CENTRAL:-127.0.0.1:18080}

# ── the private compositor (--private-display) ─────────────────────────────────────────────────────────────
group=
stop_private() {
  # Its whole process group (dbus-run-session, its dbus-daemon, KWin), by the group's id.
  if [ -n "$group" ] && kill -0 -- "-$group" 2>/dev/null; then
    kill -TERM -- "-$group" 2>/dev/null
    for _ in $(seq 1 50); do kill -0 -- "-$group" 2>/dev/null || break; sleep 0.1; done
    kill -KILL -- "-$group" 2>/dev/null
  fi
  group=
}
cleanup() { stop_private; rm -rf "$work"; }
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
start_private() {
  local dir=$work/display sock=wl-decibell-st-$$
  command -v kwin_wayland >/dev/null && command -v dbus-run-session >/dev/null \
    || { echo "selftest.sh: --private-display needs kwin_wayland and dbus-run-session" >&2; exit 1; }
  mkdir -p "$dir"/config "$dir"/data "$dir"/cache "$dir"/state
  # A session bus that activates nothing (no <servicedir>): KWin is the only client that ever owns a name there.
  cat >"$dir/bus.conf" <<'EOF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
EOF
  # setsid: a session and process group of its own (the shell records its id: the group to stop).
  XDG_CONFIG_HOME=$dir/config XDG_DATA_HOME=$dir/data XDG_CACHE_HOME=$dir/cache XDG_STATE_HOME=$dir/state \
    setsid sh -c 'echo $$ >"$1/group"; exec dbus-run-session --config-file="$1/bus.conf" -- sh -c '"'"'printf %s "$DBUS_SESSION_BUS_ADDRESS" >"$1/bus.tmp" && mv "$1/bus.tmp" "$1/bus"; shift; exec "$@"'"'"' sh "$@"' \
    sh "$dir" kwin_wayland --virtual --no-lockscreen --no-global-shortcuts --socket "$sock" \
    --width 1920 --height 1080 --scale "${DECIBELL_SELFTEST_SCALE:-1}" </dev/null >"$dir/kwin.log" 2>&1 &
  for _ in $(seq 1 200); do
    [ -z "$group" ] && [ -s "$dir/group" ] && group=$(cat "$dir/group")
    if [ -n "$group" ] && [ -S "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/$sock" ] && [ -s "$dir/bus" ] \
      && DECIBELL_KWIN_BUS=$(cat "$dir/bus") "$here/../../tools/perf/winctl.sh" list >/dev/null 2>&1; then
      private_env=(-u DISPLAY WAYLAND_DISPLAY="$sock" DECIBELL_KWIN_BUS="$(cat "$dir/bus")")
      echo "selftest.sh: a private compositor on $sock (process group $group, its own bus, scale ${DECIBELL_SELFTEST_SCALE:-1})"
      return
    fi
    sleep 0.1
  done
  echo "selftest.sh: the private compositor didn't come up (log: $dir/kwin.log)" >&2
  tail -5 "$dir/kwin.log" >&2
  exit 1
}
private_env=()
if [ "$display" = private ]; then
  start_private
fi

pass=0; failed=(); skipped=(); inconclusive=()
for name in "$@"; do
  profile=$work/profile; rm -rf "$profile"; mkdir -p "$profile"
  log=$work/$name.log
  start=$(date +%s)
  # --close: the lock is held by flock itself, not inherited by the app's children, so a child that
  # outlives its test can't hold every other session's tests up.
  where=()
  if [ "$display" = private ] && ! needs_real "$name"; then
    where=("${private_env[@]}")
  elif [ "$display" = private ]; then
    echo "(on the real display: $name needs the desktop)"
  fi
  env "${where[@]}" DECIBELL_USER_DATA_DIR="$profile" flock --close "$lock" \
    timeout "${DECIBELL_SELFTEST_TIMEOUT:-420}" "$bin" --selftest "$name" >"$log" 2>&1
  rc=$?
  took=$(( $(date +%s) - start ))
  if [ $rc = 0 ] && grep -aq 'INCONCLUSIVE' "$log"; then
    # A test that could not measure (the desktop disturbed every try) says so and exits 0: not a pass.
    inconclusive+=("$name"); echo "INCONCLUSIVE $name: $(grep -a 'INCONCLUSIVE' "$log" | head -2 | cut -c1-300 | tr '\n' '|')"
  elif [ $rc = 0 ] && grep -aqE 'SKIP:|SKIPPED' "$log"; then
    # A test that could not run (no fixture, no KWin helper, the stack down) exits 0: never count it as a pass.
    skipped+=("$name"); echo "SKIP $name: $(grep -aE 'SKIP:|SKIPPED' "$log" | head -2 | cut -c1-300 | tr '\n' '|')"
  elif [ $rc = 0 ]; then
    pass=$((pass + 1)); echo "PASS $name (${took}s, with the wait for the lock)"
  else
    failed+=("$name")
    echo "FAIL $name rc=$rc (${took}s): $(grep -aE 'FAIL|panicked|SKIP:|SKIPPED' "$log" | head -3 | cut -c1-300 | tr '\n' '|')"
  fi
  [ -z "$logs" ] || cp "$log" "$logs/$name.log"
done
echo "== $pass passed, ${#failed[@]} failed${failed:+: ${failed[*]}}, ${#skipped[@]} skipped${skipped:+: ${skipped[*]}}, ${#inconclusive[@]} inconclusive${inconclusive:+: ${inconclusive[*]}}"
[ ${#failed[@]} = 0 ] && [ ${#skipped[@]} = 0 ] && [ ${#inconclusive[@]} = 0 ]
