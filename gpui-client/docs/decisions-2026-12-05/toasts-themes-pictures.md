# Implementation notes: toasts, themes and pictures (owner's decisions of 2026-12-05)

Decisions covered, in this order: a1 (toasts in the middle view, "New sign-in" as a banner), a22 T-6, T-10, T-11,
T-12, T-14, and a15. Every path is from the repository root (`/home/sun/Desktop/decibell`, branch `gpui-client`,
head `0836a57e`). Nothing here changes what is heard, and none of it
touches `proto/`, `src/` or `crates/decibell-core`.

Two findings made while reading, which bear on more than one section:

- **`Pictures::clear` is never called by the app.** `gpui-client/crates/decibell-chat-content/src/pictures/mod.rs:918` says it
  "forgets everything (sign-out)", and the module doc (`mod.rs:25`) says sources refused for their size are
  "forgotten at sign-out", but the only caller is a unit test (`gpui-client/crates/decibell-chat-content/src/pictures/tests.rs:222`).
  A search for every `.clear(cx)` outside tests found none for the picture pipeline. Today the encoded cache,
  the decoded pictures no list wants and the too-large set survive a sign-out. a15 below wires it.
- **The vertical place of a toast barely changes with a1.** At the default window size with no banner, the
  middle view's content starts at the same height the 158 px constant was computed for (title bar 32 + server bar
  64 + workspace border 1 + header 48 = 145 px, so 14 px below is 159 px). What a1 changes is the horizontal
  centre (the middle column's, not the window's), the fallback for pages without columns, and that toasts follow
  the banners. The re-measurement will therefore show much the same coverage over Settings and dialogs, shifted
  sideways; say so to the owner when you hand him the new table.

---

## a1. Toasts move into the middle view; "New sign-in" becomes a banner

**Decided.** His words (HANDOFF §6 a1): "Toasts should be in the canvas area of middle views (like text messages
areas, etc. the way it is in Discord). For the "New sign-in" notifications, let's use the other type that we
already use for the privacy notification about Decibell sending telemetry for bugfixing." His answer to the
follow-up: while Settings or a dialog is open over that area, a toast keeps its place and is drawn **above** the
dialog. Then `docs/toast-coverage.md` is measured again and he is told what a toast still covers.

**Today.**

- Who raises toasts: event handlers push into the model's store (`gpui-client/crates/decibell-model/src/stores/toasts.rs:38-111`);
  `ToastMirror` (`gpui-client/crates/decibell-shell/src/overlays.rs:316-391`) copies each into the kit's store
  (`gpui-client/crates/decibell-ui/src/toast.rs:117-213`); some views push straight into the kit's store (`Toasts::push`,
  `toast.rs:151`).
- Who draws them: the root view of the window adds `ToastStack::new()` after the title bar and the cached content
  (`gpui-client/crates/decibell-app/src/root.rs:173`). `ToastStack::render` (`toast.rs:236-268`) reads the visible window
  (`visible_window_bounds`, `gpui-client/crates/decibell-ui/src/popover.rs:84-103`) during **render**, and puts a column as wide as
  the window, `items_center`, `px_4`, into a deferred layer at `TOAST_PRIORITY` (`toast.rs:253-265`) placed with
  `Placement::At(bounds.origin + (0, TOAST_TOP_OFFSET))`.
- `TOAST_TOP_OFFSET` is 158 px (`toast.rs:215-217`; its comment: title bar 32 + server bar 64 + channel header 48
  + 14). It ignores the strips above the server bar (each pushes the chat down 32 or 36 px, not the toasts), the
  side columns, and pages with no columns (the sign-in page).
- Layering: `TOAST_PRIORITY` = 1000 (`gpui-client/crates/decibell-ui/src/layer.rs:32-33`), above modals (10) however deeply they
  nest (`layer.rs:17-19`). Cards are at most 440 px wide (`toast.rs:355`) and `occlude()` what is under them
  (`toast.rs:345`). This already satisfies "drawn above the dialog": keep it.
- The "New sign-in" notice: `devices_changed` (`gpui-client/crates/decibell-model/src/events/misc.rs:25-50`) pushes a **20 s
  warning toast**, title "New sign-in to your account", body `"{place}. If this wasn't you, sign that device out
  and change your password."`, where `{place}` is the device's title (`device_title`,
  `gpui-client/crates/decibell-model/src/live/devices.rs:77-80`: its OS name, else its platform's label) and its address joined by
  " · " (`misc.rs:36-38`). Its action **"Review devices"** sets the settings tab to `"devices"` and opens
  `modal::SETTINGS` (`misc.rs:40-46`); running an action dismisses the toast (`toast.rs:26`, `:426-430`). Two
  devices give two toasts (their bodies differ, so the dedupe of `stores/toasts.rs:65` doesn't merge them).
- The crash-report notice the owner means is drawn by `crash_reporting_banner`
  (`gpui-client/crates/decibell-shell/src/main_view.rs:270-310`), a hand-built strip: 36 px (`h_9`), bottom divider, `accent_soft`
  fill, 12 px `accent_bright` text, a 24 px dismiss box with `IconName::SettingsX` and the tooltip "Dismiss". It
  shows while `crash_reporting_consent_shown` is false (`main_view.rs:254`) and its dismiss sets it for good
  (`main_view.rs:304-307`). The kit has the same look as `Banner::notice` (`gpui-client/crates/decibell-ui/src/structure.rs:346-444`,
  Notice branch `:414-441`: `h_9`, `accent_soft`, 12 px `accent_bright`, an `IconName::Close` small
  `IconButton`), used today only by the kit gallery (`gpui-client/crates/decibell-ui/src/kit.rs:779`). `Banner` has no action
  link and no probe.
- How the strips stack: `MainView::render`'s column (`main_view.rs:202-267`): "Connection lost. Reconnecting..."
  (`:207-213`, 32 px) or the certificate strip (`:214-248`, 32 px), then the crash notice (`:254`), then the
  server bar (`:259`, `BAR_HEIGHT` 64, `gpui-client/crates/decibell-shell/src/server_bar.rs:80`) and the workspace (`:260-263`:
  `px_2 pb_2` gutter, a 1 px border at `:165`).
- What "the middle view" is, per view (geometry at 1280 × 800, sidebar 240 px, no banner, from the visible
  window's top-left):
  - A text channel: `ServerPane` (`gpui-client/crates/decibell-shell/src/server_pane.rs:200-214`): the channel header (`h_12`,
    `:111`) spans the chat and the right panel; the chat column is the wrapper at `server_pane.rs:212`, left of
    the member list (260 px, `gpui-client/crates/decibell-shell/src/members.rs:37`) or of docked search results. Chat column
    x 249–1011, its top 145 px. Below 1024 px search results float over the chat (`gpui-client/crates/decibell-search/src/panel.rs:3-4`):
    the chat column keeps its full width.
  - A DM: `DmPane` (`gpui-client/crates/decibell-home/src/dm/mod.rs:87-122`): the conversation (`main`, `:103-118`, whose header is
    `h_12`, `gpui-client/crates/decibell-home/src/dm/header.rs:190`) and the friends rail (260 px, `gpui-client/crates/decibell-home/src/friends/rail.rs:20`)
    while `dm_friends_panel` is on. With "Select a conversation…" (`dm/mod.rs:110-117`) there is no header.
  - Home: the Friends page fills the pane (`gpui-client/crates/decibell-home/src/friends/page.rs:635-653`, header `h_12` at `:644`).
  - Voice: `VoicePane` fills the pane (header `h_12`, `gpui-client/crates/decibell-voice/src/pane.rs:466`; no side column); in
    window fullscreen the focused stream is drawn over the whole window and the header is gone (`pane.rs:352-358`).
  - Discover (Browse): the pane fills the workspace with no sidebar and no 48 px header (`main_view.rs:136-140`,
    `gpui-client/crates/decibell-servers/src/browse.rs:361`).
  - The pane box of every view is the wrapper at `main_view.rs:190-199` (x 249–1271 with a sidebar, 9–1271 for
    Discover; top 97 px).
  - Narrow windows: the main layout folds nothing. The window's minimum is 800 × 600
    (`gpui-client/crates/decibell-app/src/window.rs:14`); the sidebar is the user's 180–480 px
    (`gpui-client/crates/decibell-model/src/stores/layout.rs:20-22`); only the settings frame folds (below 1024 px) and search
    results float. At 800 px with a 480 px sidebar and the member list on, the chat column is 42 px wide.
- Caching that matters: the root's content is a cached view (`root.rs:166-171`), as are the shell, `MainView`,
  `ServerPane`, the panes and the sidebar. GPUI replays a cached view only when its bounds, content mask, text
  style and opacity are unchanged and it isn't dirty (`gpui-client/vendor/gpui-src/crates/gpui/src/view.rs:596-617`);
  a replay runs none of its elements' closures. Deferred layers are prepainted after the whole main tree
  (`gpui-client/vendor/gpui-src/crates/gpui/src/window.rs:4256-4261`).

**Change.**

Toast placement (testable rules):

1. While the signed-in layout shows, the toast stack is centred horizontally on the **middle column** and its
   first card's top edge is **14 px below the bottom of the middle column's 48 px header** (after the 200 ms
   entrance; ±1 px). Middle column per view: a text channel's chat column (left of the member list or docked
   search results); a DM's conversation (left of the friends rail); Home's Friends page; the voice pane; Discover's
   pane (no header: 14 px below its top); a DM pane with no conversation (no header: 14 px below its top).
   Expected numbers at 1280 × 800, sidebar 240, no banner: text channel with members, centre x 630, top 159; DM
   with the rail, 630 / 159; DM without, Home, voice, 760 / 159; Discover 640 / 111.
2. The stack keeps its cards' own widths (≤ 440 px, unchanged) and is never wider than its widest card. When the
   column is narrower than a card, the stack overflows onto the side columns. It is then shifted so that it stays
   at least 8 px (`MENU_MARGIN`, `popover.rs:28`) inside the visible window on both sides.
3. With no middle view (the sign-in and sign-up pages, the booting blank, any window without the shell: the kit
   gallery, test windows), the stack is centred on the visible window and its top is 14 px below the title bar
   (32 + 14 = **46 px** from the visible top).
4. Layering is unchanged: toasts stay at `TOAST_PRIORITY`, above Settings, every dialog, the image viewer and the
   incoming-call card. With Settings or a dialog open, a toast is exactly where it would be without it.
5. A strip appearing or going above the server bar (connection lost, certificate, new sign-in, crash notice), the
   sidebar being resized, the member list or the friends rail toggled, search results docking: the toasts move in
   the **same frame** as the middle column.
6. Everything else of a toast is unchanged: severities, lifetimes, dedupe, `occlude`, keyboard closing, ✕ and
   action.

The "New sign-in" banner:

7. A typed sign-in on another device (`DevicesChangedPayload.new_device`) no longer raises a toast. It shows a
   **notice banner** (the `Banner::notice` look) across the top of the signed-in layout, until the person
   dismisses it. Text, one line, truncated with "…" when the window is too narrow:
   - one sign-in: `New sign-in to your account: {place}. If this wasn't you, sign that device out and change your password.`
   - n ≥ 2 since the banner was last dismissed: `{n} new sign-ins to your account, the latest: {place}. If one
     wasn't you, sign it out and change your password.` (`{n}` through `Regional::get().group(n)`,
     `gpui-client/crates/decibell-model/src/regional/mod.rs:618`).
   - `{place}` is built exactly as today (`misc.rs:36-37`): the device title and the address, empty parts left out,
     joined by " · ".
8. The banner has a link **"Review devices"** (opens Settings → Devices as today, and dismisses the banner) and a ✕
   ("Dismiss").
9. Several sign-ins: one banner. A sign-in by a device already counted (same device id) changes nothing; a new id
   adds one to the count and becomes "the latest".
10. Memory only: the banner does not survive a restart and is cleared at sign-out (it belongs to the account that
    was signed in).
11. Stacking: connection strip (if any) first, then the new sign-in banner, then the crash-report notice, then the
    server bar. Both notices can show together (72 px of strips).

**Where and how.**

1. **The toast area, recorded where it is laid out** (`gpui-client/crates/decibell-ui/src/toast.rs`, new code near `:215`).
   A per-window record of two boxes, written by invisible canvases during prepaint:
   - the **pane**: the box `MainView` gives the active view, tagged with the view and the height of the header at
     its top;
   - the **column**: the narrower box a view with a side column records itself (the chat column, the DM
     conversation), tagged with the same view name.
   The column is used only when its tag equals the pane's tag; otherwise the pane is used. This is what keeps a
   stale column (left from the previous view) from being used: `MainView` re-records the pane (with the new tag)
   in the very frame the view changes, while the new view's own pane is a fresh entity whose recorder runs in that
   frame too. A view that records no column (Home, voice, Discover, the voice crate's stand-in DM pane) gets the
   pane box.
   Sketch (names are proposals):
   ```rust
   #[derive(Clone, Copy)]
   struct Recorded { view: &'static str, bounds: Bounds<Pixels>, header: Pixels }
   #[derive(Clone, Copy, Default)]
   struct Area { pane: Option<Recorded>, column: Option<Recorded> }
   thread_local! { static AREAS: RefCell<HashMap<gpui::WindowId, Area>> = RefCell::default(); }

   /// An invisible child filling its `relative()` parent: the pane toasts centre on.
   pub fn toast_pane(view: &'static str, header: Pixels) -> impl IntoElement {
       canvas(move |bounds, window, _| record(window, |a| a.pane = Some(Recorded { view, bounds, header })), |_, _, _, _| {})
           .absolute().size_full()
   }
   pub fn toast_column(view: &'static str, header: Pixels) -> impl IntoElement { /* same, into `column` */ }
   pub fn clear_toast_area(window: &Window) { /* AREAS.remove(window id) */ }
   /// (centre x, top of the content under the header), or None.
   pub(crate) fn toast_anchor(window: &Window) -> Option<(Pixels, Pixels)> {
       let area = /* AREAS[window id] */;
       let chosen = match (area.pane, area.column) {
           (Some(p), Some(c)) if c.view == p.view => c,
           (Some(p), _) => p,
           _ => return None,
       };
       Some((chosen.bounds.center().x, chosen.bounds.top() + chosen.header))
   }
   ```
   The window id is `window.window_handle().window_id()` (as `gpui-client/crates/decibell-chat-content/src/pictures/mod.rs:1004`
   uses it). Export the three public functions from `gpui-client/crates/decibell-ui/src/lib.rs:60`.
2. **Place the stack at prepaint, not at render** (`gpui-client/crates/decibell-ui/src/popover.rs:105-123`, `:207-251`). Add a
   variant `Placement::Toasts` and compute it in `Placed::prepaint`, where the main tree's recorders have already
   run this frame (the deferred layer is prepainted after the root, `window.rs:4256-4261`):
   ```rust
   Placement::Toasts => {
       let w = visible_window_bounds(window, cx);
       let (centre, top) = crate::toast::toast_anchor(window)
           .unwrap_or((w.center().x, w.top() + crate::TITLEBAR_HEIGHT));
       let left = (centre - child_bounds.size.width / 2.)
           .max(w.left() + MENU_MARGIN)
           .min(w.right() - child_bounds.size.width - MENU_MARGIN);
       point(left, top + TOAST_GAP) // TOAST_GAP = px(14.)
   }
   ```
   `TITLEBAR_HEIGHT` is `gpui-client/crates/decibell-ui/src/titlebar.rs:14` (32 px).
3. **`ToastStack::render`** (`toast.rs:236-268`): drop `visible_window_bounds` and `TOAST_TOP_OFFSET`
   (`toast.rs:215-217`); the layer becomes
   `layer(TOAST_PRIORITY, Placed::new(Placement::Toasts).child(div().flex().flex_col().items_center().gap_2().children(cards)))`
   (no `.w(...)`, no `.px_4()`: the column is as wide as its widest card). Update the doc comments at
   `toast.rs:1-2` and `:219-226`.
4. **Recorders.**
   - `gpui-client/crates/decibell-shell/src/main_view.rs:190-199` (the pane wrapper): add `.relative()` and
     `.child(decibell_ui::toast_pane(tag, header))`, with `(tag, header)` by `view`: Server `("server", 48)`,
     Dm `("dm", 48)`, Home `("home", 48)`, Voice `("voice", 48)`, Browse `("browse", 0)`.
   - `gpui-client/crates/decibell-shell/src/server_pane.rs:212` (the chat column wrapper): add `.relative()` and
     `.child(decibell_ui::toast_column("server", px(0.)))` (this box starts under the header).
   - `gpui-client/crates/decibell-home/src/dm/mod.rs:104-117`: both arms of `main` get `.relative()` and
     `toast_column("dm", px(48.))` for a conversation, `toast_column("dm", px(0.))` for the empty state.
   - `gpui-client/crates/decibell-shell/src/shell.rs:64-79`: in the `Page::Booting` and `Page::SignIn` arms call
     `decibell_ui::clear_toast_area(window)` (the main view is dropped there; without this the sign-in page would
     reuse the last main view's box).
5. **The banner kit** (`gpui-client/crates/decibell-ui/src/structure.rs:356-444`): give `Banner` an optional action and probes:
   `.action(label, handler)` drawn as a `LinkButton` (`gpui-client/crates/decibell-ui/src/button.rs:452-540`: 12 px, weight 600,
   `accent_bright`, underline on hover: the right look on `accent_soft`) between the text and the ✕;
   `.probe(key)` recording `{key}` on the strip, `{key}-action` on the link (`LinkButton::probe`) and
   `{key}-dismiss` on the ✕ (wrap the `IconButton` in a `relative()` div with
   `decibell_harness::probes::probe`, as the toast's ✕ does at `toast.rs:437-451`). Put the text in a
   `flex_1().min_w_0()` box with `Label::truncate()`; the link and ✕ `flex_none()`. Add the strip with an action to
   the kit gallery (`kit.rs:772-780`).
6. **The notice's state** (`gpui-client/crates/decibell-model/src/live/devices.rs:114-126`): add to `Devices`
   ```rust
   pub sign_in_notice: Option<SignInNotice>,
   pub struct SignInNotice { pub latest: Device, pub count: u32, ids: Vec<i64> }
   ```
   with `note_sign_in(&mut self, device: Device, cx)` (ignore an id already in `ids`; else push it, `count += 1`,
   `latest = device`; notify) and `dismiss_sign_in_notice(&mut self, cx)`, plus
   `pub fn sign_in_notice_text(notice: &SignInNotice) -> SharedString` building the texts of rule 7 (the place
   string moves here from `misc.rs:36-38`). `Devices::reset` (`devices.rs:209-213`) already rebuilds from
   `Default`, so the sign-out in `logged_out` (`misc.rs:85`) clears the notice.
7. **The event** (`gpui-client/crates/decibell-model/src/events/misc.rs:35-49`): replace the toast push with
   `model.live.devices.update(cx, |d, cx| d.note_sign_in(Device::from(new_device), cx))` (`From<&DevicePayload>`
   exists at `devices.rs:52-66`). Move the action's body (`misc.rs:42-45`) into
   `gpui-client/crates/decibell-model/src/actions/devices.rs` as `review_new_sign_ins(cx)`: set the tab, open `modal::SETTINGS`,
   dismiss the notice. Fix the doc line `gpui-client/crates/decibell-model/src/events/todo.rs:188`.
8. **Draw it** (`gpui-client/crates/decibell-shell/src/main_view.rs`): add `sign_in_notice: Option<(i64, u32)>` (latest id,
   count) to `Shown` (`:35-44`) and to `shown()` (`:59-66`); add
   `.store_if(&model.live.devices, cx, move |this, _, cx| check(this, cx))` to the watch (`:77-84`; the devices
   store notifies on every list load, the `check` keeps those from re-rendering). In `render`, after the
   certificate strip (`:248`) and before the crash notice (`:254`):
   `Banner::notice("sign-in-banner", text).action("Review devices", |_, _, cx| actions::devices::review_new_sign_ins(cx)).on_dismiss(...dismiss_sign_in_notice...).probe("sign-in-banner")`,
   and `crate::probes::text("sign-in-banner", &text)` so self-tests can read it.
9. **Headless dump** (`gpui-client/crates/decibell-model/src/bin/headless/live.rs:811-814`): add `"signInNotice": { "count",
   "latestId", "text" }` to the `devices` dump, for `tests/stack_live.rs`.
10. **Optional, recommended**: draw the crash-report notice with the same `Banner::notice` (keeping its probe
    names `crash-banner`, `crash-banner-dismiss`, which self-tests use) so the two strips can't drift apart; see
    Open points.
11. **The coverage measurement** (`gpui-client/crates/decibell-app/tests/toast_coverage.rs`). It is a measurement test, not a check
    (`toast_coverage.rs:1-10`): built with `--features capture`, it opens every screen in `SCREENS`
    (`:23-63`) at 1280 × 800 and 800 × 600, pushes a one-line and a two-line toast, and prints a Markdown table
    (written to `$DECIBELL_TOAST_COVERAGE` when set, `:201-203`). Before running it again:
    - fix its header comment (`:1-3`, "158 px below the window's top");
    - add the main views without a dialog, so the owner sees what a toast covers in the middle view itself:
      `main-server`, `main-home`, `dm-plain`, `voice-stage-4` (names from `gpui-client/docs/captures.md`). For
      those, `open()` (`:81-109`) must call `registry::init_features(cx)` instead of `join_features` (`:90`), as
      the capture tool does for `main-*` screens (`gpui-client/crates/decibell-app/src/bin/capture.rs:171-176`), or the feature
      panes (and the DM column recorder) aren't there;
    - expect "Inside: window" for those rows (no dialog), so every control counts, as the code already does
      (`:133-139`);
    - note that the settings screens draw the signed-in shell on Home (`gpui-client/crates/decibell-settings/src/screens.rs:20-25`,
      `gpui-client/crates/decibell-settings/src/fixture.rs:266`): the toast is centred on the Friends page (x 760 at 1280 wide), not
      on the window; screens without the shell (`kit-dialogs`, and any whose builder doesn't draw `Shell`) show
      the fallback (rule 3).
    The command used on 2026-12-04 is not written down anywhere; the same form as `docs/captures.md`'s
    `theme_screens` command works, from `gpui-client/`:
    ```sh
    CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
      DECIBELL_TOAST_COVERAGE=/tmp/toast-coverage.md \
      tools/heavy.sh cargo test --locked --release -p decibell-app --features capture --test toast_coverage -- --nocapture
    ```
    Then rewrite `gpui-client/docs/toast-coverage.md` around the new table (method, sizes, summary of what is still
    covered, per view and per dialog) and give the owner the summary.

**Tests.**

- Must still pass unchanged: `decibell-ui` `toast::tests::an_empty_body_is_no_body` and
  `a_title_only_toast_closes_from_the_keyboard` (`toast.rs:465-517`; the latter is a bare window: the fallback);
  `layer::tests::nested_layers_stack_on_their_parent` (`layer.rs:138-150`); `decibell-model`
  `stores::toasts` tests (`stores/toasts.rs:119-157`); `decibell-shell`
  `overlays::tests::a_toast_closed_in_the_stack_leaves_the_model` (`overlays.rs:399-414`); self-test `kit-toast`
  (`gpui-client/crates/decibell-ui/src/kit_tests.rs:894-947`, no frame after the toast leaves); `decibell-app`
  `tests/theme_screens.rs` (screens `toasts-main`, `toasts-dialog`).
- To change: self-test `kit-toast-input` (`kit_tests.rs:68-69`, `:980-1060`): its window has no shell, so it now
  checks the fallback: `top` = 46 px (not 158) at `:1015`, centred at `:1016`; update its `about`.
- New unit tests, `decibell-ui`: make the placement a pure function
  (`fn toast_origin(anchor: Option<(Pixels, Pixels)>, window: Bounds<Pixels>, stack: Size<Pixels>) -> Point<Pixels>`)
  called by `Placed::prepaint`, and test: centred on the anchor and 14 px below it; clamped 8 px inside the window
  on either side; no anchor → 46 px under the visible top, centred. And for the record: a column whose tag differs
  from the pane's is ignored; `clear_toast_area` gives `None`.
- New self-test, `decibell-shell` (in the app on the local stack, beside `shell-navigate`,
  `gpui-client/crates/decibell-shell/src/selftests.rs:303-309`), e.g. `shell-toast-place`: in #general (member list on and off), a
  DM (rail on and off), Home, a voice channel and Discover, push `Toast::info("Placed")` and compare the
  `toast:<id>` probe's centre x and top with the middle column's bounds (add a probe on each recorder's parent,
  e.g. `toast-area`) to ±1 px; show the crash notice or a sign-in banner and check the toast moved down by 36 px in
  the same frame; open Settings and check the toast's bounds didn't move.
- `decibell-model`: rewrite the end of `a_new_device_is_announced_and_sign_out_clears_people`
  (`gpui-client/crates/decibell-model/src/live/tests.rs:1038`, assertions `:1057-1063`): no toast; `sign_in_notice` has count 1
  and the text "New sign-in to your account: Windows · 203.0.113.4. If this wasn't you, …"; a second device → count
  2 and the plural text; the same id again → still 2; `LoggedOut` → `None`. A unit test in `live/devices.rs` for
  `note_sign_in` / `sign_in_notice_text` (dedupe, plural, empty address).
- `decibell-model/tests/stack_live.rs` `devices_list_and_sign_out` (`:299`, assertion `:335-336`): assert on the
  `devices` dump's `signInNotice` instead of the `toasts` dump.
- `decibell-settings` self-tests: rename `settings-new-sign-in-toast` to `settings-new-sign-in-banner`
  (`gpui-client/crates/decibell-settings/src/selftests/accounts.rs:9-10`, `:38-41`) and rewrite `check_new_sign_in`
  (`accounts.rs:264-297`): wait for probe `sign-in-banner`, read its text (`probes::text_of("sign-in-banner")`,
  ends with ". If this wasn't you, sign that device out and change your password."), click
  `sign-in-banner-action`, Settings opens on Devices, the banner is gone, the new device is listed. Replace
  `close_new_sign_in_toast` (`gpui-client/crates/decibell-settings/src/selftests.rs:665-673`, used by `settings-password`
  `selftests.rs:997` and `settings-password-wrong` `accounts.rs:307`) with a wait for the banner (nothing to
  close; keep `close_toasts` for "Username changed" and the rest). Fix the comment on `close_toasts`
  (`selftests.rs:645-651`, "158 px").
- No sound is involved.

**Documents.**

- `docs/FEATURES.md` row "Toasts" (§9, line 177): replace "centred 158 px below the window's top edge" with the
  middle-view rule (centre of the middle column, 14 px under its header, above every dialog; the sign-in page: 14 px
  under the title bar), keep the rest, and point to the new `toast-coverage.md`. Row "Device list" (§1, line 39):
  "New typed sign-ins notify the other devices" → "… with a banner at the top of the window ("New sign-in to your
  account: …", Review devices, ✕) that stays until dismissed; memory only". Row "Crash reports" (line 176): may
  mention that it stacks under the sign-in banner.
- `gpui-client/PARITY.md` 9.15 (line 187): drop "Missing: a1", list `shell-toast-place`, the new unit tests and the
  re-measured `toast_coverage.rs`; `kit-toast-input` now "46 px under the visible top without a shell". Rows 1.5,
  9.1, 9.2 (lines 49, 173, 174): `settings-new-sign-in-toast` → `settings-new-sign-in-banner`.
- `gpui-client/HANDOFF.md` §6 a1 (line 1733): mark built (commit) and say what the new coverage table shows;
  c1 (line 1982): "a toast of each severity" now over the middle view of each kind, and the sign-in banner with the
  crash notice. `gpui-client/docs/toast-coverage.md`: rewritten from the new run. `gpui-client/docs/audit2-a.md`
  A-2 (line 114) and `audit2-d.md` D-21 (line 308): outcome "built (a1)". A review-log entry
  (`docs/reviews/2026-08-23-community-server-review.md`, CLAUDE.md "Workflow conventions").

**Traps.**

- **Cached views.** The recorders are canvases inside cached views; a replayed view runs none of their closures,
  which is correct only because a replay means the bounds didn't change. Never "reset the area every frame":
  the replayed recorders would not write it back and toasts would fall back to the window. Never read the area in
  `render` either: that is the previous frame's (a resize or a strip appearing would put the toasts one frame
  behind, and with nothing else to draw, they would stay there).
- **One pane recorder per view, always in `MainView`.** If the pane recorder were inside a feature's cached pane,
  a `MainView` re-render that doesn't re-render the pane (the user panel's height changing, `main_view.rs:97`)
  would keep the old tag. The column recorders must be in the views' own trees, outside the cached children
  (`server_pane.rs:212` and `dm/mod.rs:104` are), so a member-list or rail toggle re-records them.
- **The wrapper must be `relative()`** for an `absolute().size_full()` canvas to fill it
  (`gpui-client/crates/decibell-common/src/open.rs:46-52` states the same for `BoundsCell::probe`).
- **Resources**: the canvases paint nothing and request no frame; no timers; the toast stack draws exactly the
  frames it drew before. Don't add a frame request when the area changes: the area changes only in frames that are
  drawn anyway.
- **Priority stays** at `TOAST_PRIORITY`: the owner asked for toasts above dialogs; don't move them under modals.
- **Window fullscreen** (voice): the voice pane is still laid out under the fullscreen layer, so toasts sit at its
  place, over the video (see Open points).
- **Probes in tests**: `toast_coverage.rs` refreshes the window (`window.refresh()`), which renders every view, so
  the recorders always run there; a self-test that pushes a toast right after a navigation must wait a frame
  (`draw_pending`) before reading `toast:<id>`.
- The banner must not be a toast in disguise: it lives in `model.live.devices`, never in `model.toasts` (every
  self-test that waits on "New sign-in to your account" in the toast store must be changed, see Tests; a grep for
  the title finds them all: `gpui-client/crates/decibell-ui/src/kit_tests.rs:1024`, `gpui-client/crates/decibell-app/src/capture_screens.rs:22`,
  `toast_coverage.rs:177` keep it only as sample text, which is fine).
- Counts through `Regional` (`regional/mod.rs:618`), never `format!("{n}")` (CLAUDE.md).

**Open points.**

- **Settled by the owner (2026-12-05): a toast may cover the first row of Settings or of a dialog for its 5
  seconds** ("Okay, just let the toasts cover for 5 seconds for now. We can change it later if needed."). So
  rule 4 above stands as written, and no second place for toasts while a dialog is open is to be built. The new
  coverage measurement is still owed to him after the change.
- The offset: 14 px below the middle column's 48 px header (159 px from the visible top with no strip, i.e. where
  toasts sit today). Recommended, because the owner has seen that band and it keeps every header control (channel
  name, members toggle, search box, the DM header's call buttons, the voice header's stats) clear. The alternative,
  24 px (Electron's `top-6`) from the middle column's own top, would lie over the header.
- The sign-in page fallback: 14 px under the title bar (46 px). Alternative: keep 158 px there.
- Discover and the empty DM pane have no 48 px header: recommended 14 px below their top (111 px); alternative:
  treat them as if they had one (159 px, same height everywhere).
- Window fullscreen stream: recommended, leave toasts at the voice pane's place (simplest; rare). Alternative:
  `VoicePane` records the fullscreen layer as its column, centring toasts on the screen.
- "Review devices" also dismisses the banner (as the toast's action dismissed the toast). Alternative: keep the
  banner until ✕.
- Not across restarts (recommended: the toast wasn't either; keeping it would put device addresses on disk; the
  Devices tab is the lasting record). Alternative: store it in the settings file as the crash notice's flag is.
- The banner stays when the device it names is later signed out from the Devices tab (recommended, simplest).
- Draw the crash notice with `Banner::notice` too (recommended: one look; its ✕ icon becomes `IconName::Close`
  instead of `SettingsX`, a pixel-level change he may notice).

**Size.** large: small pieces in seven crates (ui, shell, home, model, app tests, settings self-tests, the headless
dump), one self-test rewritten, one new, and a measurement to rerun and write up.

---

## T-6. Matinee's slider and threshold tracks

**Decided.** HANDOFF §6 a22: "**T-6** fix (a track colour that shows on Matinee's surfaces; the dark themes
unchanged)."

**Today.**

- Every slider's track is `theme.color_bg_lighter`: `gpui-client/crates/decibell-ui/src/slider.rs:197-198`
  (`(track, accent, thumb_bg) = (theme.color_bg_lighter, …)`), drawn at `slider.rs:349` (`.bg(track)`, a 4 px
  rounded bar). The Voice Activity Threshold bar: `gpui-client/crates/decibell-settings/src/tabs/audio.rs:776-782`
  (`.bg(theme.color_bg_lighter)`, 6 px), with the level fill drawn on top (`audio.rs:797-810`).
- Matinee's `color_bg_lighter` is #efedf3 (`gpui-client/crates/decibell-theme/src/generated.rs:510`). Its surfaces: settings pane
  `bg_dark` #f1eff5 (`generated.rs:507`; the settings pane is `bg_dark`, `gpui-client/crates/decibell-ui/src/settings.rs:308`),
  cards and menus `bg_light` #ffffff (`generated.rs:509`; cards `gpui-client/crates/decibell-settings/src/rows.rs:38`, menus
  `gpui-client/crates/decibell-ui/src/menu.rs:266`), content `bg_mid` #faf9fc (`:508`). Contrast (WCAG relative luminance, computed):
  1.02:1 on the pane, 1.16:1 on a card (the audit's 1.13:1 for the card was measured differently; either way it
  reads as empty).
- `generated.rs` is generated from Electron's `globals.css` and must not be edited by hand
  (`generated.rs:1-4`); the native-only palettes are in `gpui-client/crates/decibell-theme/src/native.rs`. `Tokens`
  (`gpui-client/crates/decibell-ui/src/theme.rs:21-81`) mirrors the palette field for field (a test fails if they differ), while
  `Theme` (`theme.rs:105-158`) carries extra fields.
- Other users of `color_bg_lighter` (60 in all, e.g. text fields `gpui-client/crates/decibell-ui/src/field.rs:357`, selects
  `gpui-client/crates/decibell-ui/src/select.rs:486`, switches' off state `gpui-client/crates/decibell-ui/src/toggles.rs:98`, row hovers
  `gpui-client/crates/decibell-settings/src/rows.rs:83`, the theme cards' hover `gpui-client/crates/decibell-settings/src/tabs/appearance.rs:120`):
  changing `bg_lighter` itself would change all of them, in every theme that shares the value. Tracks that also use
  it: the audio attachment player's seek bar and volume bar
  (`gpui-client/crates/decibell-chat-content/src/attachments.rs:1057`, `:1099`).

**Change.**

- A new native token, **track**: a slider's or level meter's empty track. Matinee: **#d6d2de**. Pure Black, Pure
  Black (OLED) and Nocturne: their `color_bg_lighter`, so nothing changes in the dark themes.
- Contrast of #d6d2de in Matinee: 1.30:1 on the settings pane (#f1eff5) — the same ratio Nocturne's track has on
  its settings pane (#2d2934 on #15121a, 1.30:1); 1.49:1 on cards and menus (#ffffff); 1.42:1 on `bg_mid`
  (#faf9fc). The accent fill on it stays readable (#6e3685 on #d6d2de 5.59:1). A stronger alternative is #cfcbd8
  (1.40:1 / 1.59:1).
- Used by: every `Slider` (Appearance's Text size and List density, Settings → Audio's volumes and push-to-talk
  release delay, the user and stream menus' volume and ducking sliders, Go Live's bitrate, a voice channel's
  bitrate in Channel Settings: the users listed by `grep "Slider::new"`) and the Voice Activity Threshold bar.

**Where and how.**

1. `gpui-client/crates/decibell-theme/src/native.rs` (beside the Pure Black palettes, `:233`, `:399`): add
   `pub const MATINEE_TRACK: Color = Color(0xd6d2_deff);` with a doc line ("T-6, owner 2026-12-05: Matinee's
   `bg-lighter` is its pane's colour").
2. `gpui-client/crates/decibell-theme/src/lib.rs`, in `impl ThemeId` next to `chrome_style` (`:334-342`):
   ```rust
   /// A slider's or meter's empty track (native only; Electron used `--color-bg-lighter`).
   pub fn track(self) -> Color {
       match self { ThemeId::Matinee => native::MATINEE_TRACK, _ => self.palette().color_bg_lighter }
   }
   ```
   (A method, not a `ThemeChromeStyle` field: the test at `lib.rs:511` requires Nocturne and Matinee to keep
   `ThemeChromeStyle::LEGACY`.)
3. `gpui-client/crates/decibell-ui/src/theme.rs`: add `pub color_track: Hsla` to `Theme` (`:105-127`) and set
   `color_track: hsla(id.track())` in `Theme::new` (`:131-158`; `hsla` is `theme.rs:244`). Not in `Tokens`.
4. `gpui-client/crates/decibell-ui/src/slider.rs:198`: `(theme.color_track, theme.color_accent, theme.color_bg_light)`.
5. `gpui-client/crates/decibell-settings/src/tabs/audio.rs:782`: `.bg(theme.color_track)`.
6. If the owner agrees (Open points): `gpui-client/crates/decibell-chat-content/src/attachments.rs:1057` and `:1099` likewise.
7. Add a "track" swatch to the token gallery (`gpui-client/crates/decibell-ui/src/gallery.rs:182`).

**Tests.**

- New unit test in `decibell-theme` (`lib.rs` tests): `the_track_shows_on_matinee_and_is_unchanged_elsewhere`:
  for Pure Black, OLED and Nocturne `track() == palette().color_bg_lighter`; for Matinee the WCAG contrast of
  `track()` against `color_bg_dark`, `color_bg_mid` and `color_bg_light` is at least 1.3:1 (write the small
  luminance helper in the test).
- Must still pass: `decibell-theme` `every_theme_resolves_every_field` (`lib.rs:467`),
  `theme_ids_match_the_generated_tables` (`lib.rs:505`), `gen-theme/check.sh` (nothing generated changes),
  `decibell-ui`'s `Tokens` field-list test; `decibell-app` `tests/theme_screens.rs` (its rule "no exact colour of
  another theme's `--color-bg-*`" holds: #d6d2de is no theme's bg colour).
- By eye: captures `settings-appearance` and `settings-audio-processing` in Matinee (`docs/captures.md`), before /
  after; the owner's c1.

**Documents.** `docs/FEATURES.md` row "Settings → Appearance" (line 165): one clause, "Matinee's slider and meter
tracks are darker than its panes (native only, a22 T-6)". `gpui-client/PARITY.md` 9.3 (line 175): remove T-6 from
"Missing". `gpui-client/HANDOFF.md` §6 a22 (line 1800): T-6 built. `gpui-client/docs/audit2-themes.md` T-6
(line 29): outcome "Fixed".

**Traps.**

- Don't edit `generated.rs` or Matinee's `bg_lighter`: fields, selects, switches and hovers would change with it.
- `theme.color_track` is on `Theme`, not `Tokens`: code that copies tokens into its own snapshot
  (`gpui-client/crates/decibell-shell/src/ink.rs:36-43`, `gpui-client/crates/decibell-composer/src/ink.rs:37`) won't have it; read it from
  `cx.theme()`.
- The disabled slider fades the whole track (`slider.rs:350`): fine, same as before.

**Open points.**

- #d6d2de (recommended: Nocturne's pane ratio) or the stronger #cfcbd8.
- The audio attachment player's seek and volume tracks (`attachments.rs:1057`, `:1099`) are the same kind of track
  with the same problem on light cards: recommended to switch them too (the decision names "slider and threshold
  tracks"; he may want only those).

**Size.** small: one colour, one method, one field, two (or four) call sites.

---

## T-10. Message text breaks between words

**Decided.** HANDOFF §6 a22: "**T-10** message text breaks between words; only a word too long for a line breaks
inside."

**Today.**

- `Wrapping::MESSAGE` (`gpui-client/crates/decibell-text/src/style.rs:180-185`) is `white_space: PreWrap`,
  `word_break: WordBreak::BreakAll`, `overflow_wrap: OverflowWrap::Anywhere` (Electron's
  `whitespace-pre-wrap break-all [overflow-wrap:anywhere]`). `Wrapping::PRE_WRAP` (`style.rs:186-192`) is the same
  without `break-all`: exactly the decided rule.
- How the engine applies it: `Paragraph::mark_breaks` (`gpui-client/crates/decibell-text/src/paragraph.rs:620-667`) marks break
  opportunities with the UAX #14 segmenter for the mode (`gpui-client/crates/decibell-text/src/engine.rs:83-89`, `:166-171`:
  `LineBreakWordOption::BreakAll` for break-all), then Blink's ASCII pair tables (`blink_breaks::NORMAL` or
  `BREAK_ALL`, `paragraph.rs:643-662`). `Layout::next_break` (`gpui-client/crates/decibell-text/src/layout.rs:391-470`) ends a line
  at the last opportunity that fits; with `overflow_wrap: Anywhere` and no opportunity that fits, it cuts the word
  where the line is full (`layout.rs:452-470`). So `word_break: Normal` + `Anywhere` already gives "between words;
  a too-long word breaks inside".
- Who uses `MESSAGE`:
  - every message body, in channels and DMs: `Engine::rich_paragraph` (`gpui-client/crates/decibell-text/src/rich.rs:421-433`),
    reached through `rich_layout` (`rich.rs:255-276`) from the row layout (`gpui-client/crates/decibell-chat/src/row.rs:486-495`);
    pending bubbles too (`row.rs:478`).
  - the profile modal's fingerprints ("a monospaced, selectable value that breaks anywhere",
    `gpui-client/crates/decibell-home/src/profile/modal.rs:179-183`, used at `:370` and `:434`).
  - tests: `gpui-client/crates/decibell-text/tests/engine.rs:54-64`, `:78`, `:168`; the fidelity corpus maps its `"body"` cases to
    it (`gpui-client/crates/decibell-text/tests/common/mod.rs:113-121`).
- Not users: search result bodies already break at words (`BODY_WRAPPING`,
  `gpui-client/crates/decibell-search/src/result_row.rs:61-67`); the composer and the inline editor use `PRE_WRAP`
  (`gpui-client/crates/decibell-composer/src/editor.rs:61`; the code panel `gpui-client/crates/decibell-composer/src/panel.rs:413`); replies,
  notices and cards use `NORMAL` / `TRUNCATE` (`row.rs:447`, `:583`).
- The exact-height list: rows carry heights in multiples of 1/64 px and tops are recomputed outward from the row
  being read (`gpui-client/crates/decibell-chat/src/list/core.rs:1-21`). A row's height and its paint come from the same
  `RichLayout` (cached by message key, style, edited flag, width and scale, `rich.rs:263-275`); the wrapping is not
  in the cache key because it is one constant.
- The fidelity corpus (`gpui-client/crates/decibell-text/tests/data/fidelity.json.gz`, test
  `line_breaks_and_heights_match_chromium`, `gpui-client/crates/decibell-text/tests/fidelity.rs:41`): 21,943 `body` cases (the
  10k-message fixture's paragraphs and a hand-written set, measured in Chromium with `break-all`), 276 `words`
  cases (pre-wrap, breaks at words, long words anywhere: the new rule) and 276 `normal` cases.

**Change.**

- Message bodies (channels, DMs, pending and edited ones) break only at break opportunities (spaces, and the
  places Chromium's normal line breaking allows, such as after a hyphen); a word wider than the whole line breaks
  inside it, where the line is full. Example: "…stream tonight…" never splits "tonight" when a space earlier on the
  line lets it move whole to the next line.
- Nothing else changes: `pre-wrap` (spaces and newlines kept, trailing spaces hang), the line heights, CJK
  (UAX #14 already breaks between ideographs in normal mode), code blocks (`Wrapping::PRE`).
- Row heights change only for rows whose lines break differently; the 0 px rule (a history page or a live message
  moves the row being read by 0 px) is unaffected.

**Where and how.**

1. `gpui-client/crates/decibell-text/src/style.rs:180-185`: `MESSAGE` becomes
   `Self { white_space: WhiteSpace::PreWrap, overflow_wrap: OverflowWrap::Anywhere, ..Self::NORMAL }` (equal to
   `PRE_WRAP`; keep the two names, they mean different things). New doc comment: lines break between words, a word
   longer than a line anywhere (owner a22 T-10; Electron's `break-all` broke inside words).
2. Same file: add
   `pub const BREAK_ALL: Self = Self { white_space: WhiteSpace::PreWrap, word_break: WordBreak::BreakAll, overflow_wrap: OverflowWrap::Anywhere, ..Self::NORMAL };`
   documented as "Electron's message style: the fidelity corpus's `body` cases, and values that should fill their
   lines (fingerprints)".
3. `gpui-client/crates/decibell-text/tests/common/mod.rs:115`: `"body" => Wrapping::BREAK_ALL` (the vectors record what Chromium did
   with `break-all`; comparing them with the new mode would fail thousands of cases for no reason).
4. `gpui-client/crates/decibell-home/src/profile/modal.rs:183`: `Wrapping::BREAK_ALL` (keeps the fingerprints as they are; see
   Open points).
5. `gpui-client/crates/decibell-text/tests/engine.rs:74-85`: the first block's comment says "`break-all` fills the line"; it still
   passes (lines ≤ 100 px, none starts with a space) but describe it as word wrapping, and add the new test below.
6. Re-bless the list's stored geometry: run `chat-geometry` once with `DECIBELL_BLESS_ROWS=1`
   (`gpui-client/crates/decibell-chat/src/selftests.rs:923`), which rewrites `gpui-client/crates/decibell-chat/tests/data/row-geometry.json`.
   Review the diff first: only rows with wrapped text may change, and every changed row should be one whose break
   moved to a space. Then run it again without blessing.
7. Nothing to change in `rich.rs`, `row.rs` or the list.

**Tests.**

- New, `decibell-text` `tests/engine.rs`: `message_text_breaks_between_words`: with `Wrapping::MESSAGE` at a width
  where a word would straddle the edge, every line after the first starts right after a space (or a newline) and
  no line is wider than the box; a single 200-character word at 100 px gives several lines each ≤ 100 px + 1/64
  (the too-long word still breaks); `Wrapping::BREAK_ALL` on the first text does break inside a word (the old
  behaviour, kept for the corpus).
- Must pass: `line_breaks_and_heights_match_chromium` (`fidelity.rs:41`, with step 3; the `KNOWN` list at
  `fidelity.rs:24-38` keeps its `/body` ids), the `words` cases now being the ones that describe messages;
  `line_boxes_are_chromiums`, `boxes_flow_with_the_text`, `rich_layout_positions_copy_and_slots`
  (`tests/engine.rs:51`, `:165`, `:205`).
- Self-tests (`gpui-client/crates/decibell-chat/src/selftests.rs:25-37`): `chat-geometry` (after the re-bless: the 0 px rule and
  the flush bottom at every text size and scale), `chat-history` ("a page above, a live message and a page
  mid-wheel move the row being read 0 px"), `chat-resize`, `chat-switch`, `chat-selection` (double-click word
  selection is independent of line breaking, but a drag across rows reads positions). `chat-rows` and
  `content-rows` write row geometry for the Electron comparison (`tools/electron-captures/chat-rows.mjs`): rows with
  wrapped text will now differ from Electron's by design.
- What keeps the list exact, for whoever touches this later: the height the list stores and the layout it paints
  must come from one `rich_layout` call per (message, width, scale); if wrapping ever becomes a runtime choice it
  must enter the cache key (`rich.rs:264-266`) and the paragraph cache's key, or a cached paragraph laid out under
  one mode would be painted under another.

**Documents.** `docs/FEATURES.md` §6 row "Message list" (line 105) or "Formatting" (line 106): "Native client:
message text wraps between words; a word longer than a line breaks inside it (owner a22 T-10; Electron breaks
anywhere)". `gpui-client/PARITY.md` 9.3 (line 175): remove T-10 from "Missing" (and mention it in 6.1's tests
cell, line 115, with `message_text_breaks_between_words`). `gpui-client/HANDOFF.md` §6 a22: T-10 built.
`gpui-client/docs/audit2-themes.md` T-10 (line 33): "Fixed". `gpui-client/docs/electron-quirks.md`: a new entry
(the next free number after #73) recording the difference ("Differs: words, not `break-all`").

**Traps.**

- Don't change the fidelity vectors' meaning: `body` must stay `break-all` (step 3), or the test fails on thousands
  of cases that are correct.
- The re-bless is a review, not a formality: a changed row that wraps at the same places would mean something else
  moved.
- Resources: no change (one constant); the line breaker walks a little further back for long words, never per
  frame.

**Open points.**

- The profile modal's fingerprints: recommended to keep `break-all` (step 4), since they are one long token meant
  to fill their lines. Alternative: let them follow messages (their colons might then become break points).
- Regenerating the Chromium corpus with the 10k fixture's paragraphs in `words` mode (`gpui-client/crates/decibell-text/tools/README.md`,
  `chromium/page.html`) would test the new mode against 21k more cases; it needs the Electron-based tool and is not
  required (the 276 `words` cases already cover this mode). Recommended: not now.

**Size.** small: one constant, one new constant, two call sites, one test, a re-bless.

---

## T-11. The real version on the sign-in page

**Decided.** HANDOFF §6 a22: "**T-11** the sign-in page shows the running client's real version."

**Today.**

- The literal: `const VERSION_LINE: &str = "Decibell 0.6.8";` (`gpui-client/crates/decibell-shell/src/auth.rs:93-95`, "mirrored as
  is" from the renderer), drawn bottom right at 11 px, muted (`auth.rs:640-646`), on both sign-in and sign-up
  (one `AuthView`).
- The client's version: `decibell_release::VERSION` (`gpui-client/crates/decibell-release/src/lib.rs:28-29`), baked from
  `electron-client/package.json` by `gpui-client/crates/decibell-release/build.rs:16-27` (today 0.9.4), re-exported as
  `decibell_app::VERSION` (`gpui-client/crates/decibell-app/src/lib.rs:78-79`).
- About: `model.update.current_version` (set by the updater at start, `gpui-client/crates/decibell-app/src/updater.rs:92`), else
  `SettingsHooks::app_version` (`gpui-client/crates/decibell-settings/src/tabs/about.rs:61-66`), which the app sets from
  `crate::VERSION` (`gpui-client/crates/decibell-app/src/registry.rs:73`; default `gpui-client/crates/decibell-settings/src/hooks.rs:66`).
- Devices list: each device's version is what central recorded; this client reports `crate::VERSION` as
  `CoreOptions.app_version` (`gpui-client/crates/decibell-app/src/app.rs:93-99`), shown as "Decibell {app_version}"
  (`gpui-client/crates/decibell-settings/src/tabs/devices.rs:103-110`).
- `decibell-shell` doesn't depend on `decibell-settings` (the reverse holds) nor on `decibell-release`
  (`gpui-client/crates/decibell-shell/Cargo.toml:18-29`), so it can't read either source directly.

**Change.**

- The corner reads `Decibell {VERSION}` with the running build's version string exactly (e.g. "Decibell 0.9.4"; no
  "v"), same size, colour and place, on sign-in and sign-up.
- The screens (`auth`, `auth-register`) show a fixed fixture version, so captures don't change at every release.

**Where and how.**

1. `gpui-client/crates/decibell-shell`: add a global and a setter, e.g. in `auth.rs`:
   ```rust
   /// The running client's version, set by the app at start (`decibell_app::VERSION`).
   pub struct AppVersion(pub SharedString);
   impl gpui::Global for AppVersion {}
   pub fn set_app_version(version: impl Into<SharedString>, cx: &mut App) { cx.set_global(AppVersion(version.into())) }
   ```
   and export `set_app_version` from `gpui-client/crates/decibell-shell/src/lib.rs` (near `:40`).
2. `gpui-client/crates/decibell-app/src/registry.rs:73`: beside `SettingsHooks::set_app_version(crate::VERSION, cx)`, call
   `decibell_shell::set_app_version(crate::VERSION, cx);` (`init_features` runs before the window opens,
   `gpui-client/crates/decibell-app/src/app.rs:37`).
3. `gpui-client/crates/decibell-shell/src/auth.rs:93-95`: delete `VERSION_LINE`. At `:645` use
   `cx.try_global::<AppVersion>().map_or_else(|| SharedString::new_static("Decibell"), |v| format!("Decibell {}", v.0).into())`,
   and record it with `crate::probes::text("auth-version", &line)`.
4. `gpui-client/crates/decibell-shell/src/screens.rs:20-26` (`signed_out`, used by the two auth screens): if no `AppVersion` is set,
   set the fixture's version (recommended "0.1.0", the version the settings fixture gives About,
   `gpui-client/crates/decibell-settings/src/fixture.rs:270`).

**Tests.**

- New unit test in `decibell-shell` (`#[gpui::test]`, like `overlays.rs:399`): with probes enabled
  (`decibell_harness::probes::enable_for_selftest()`), `Model::init`, `set_app_version("1.2.3")`, signed out, a
  window with `Shell`: `probes::text_of("auth-version") == "Decibell 1.2.3"`; without the global it reads
  "Decibell".
- `shell-signout` (`gpui-client/crates/decibell-shell/src/selftests.rs:307`) ends on the sign-in page: add a check that
  `auth-version` reads "Decibell " followed by the `AppVersion` the app set.
- Captures `auth`, `auth-register` (corner).

**Documents.** `gpui-client/PARITY.md` 9.3: remove T-11 from "Missing". `gpui-client/HANDOFF.md` §6 a22: T-11
built. `gpui-client/docs/audit2-themes.md` T-11 (line 34): "Fixed". `gpui-client/docs/electron-quirks.md`: a new
entry ("Differs: the real version; Electron prints 0.6.8"). `docs/FEATURES.md`: nothing describes the corner;
optional clause in §1 "Sign in".

**Traps.**

- Don't add `decibell-release` as a dependency of the shell for this: the project injects the version from the app
  (as `SettingsHooks` does), and `decibell-release` is the updater and crash-report crate.
- `env!("CARGO_PKG_VERSION")` inside `decibell-shell` is the workspace's "0.1.0" (`gpui-client/Cargo.toml:38-39`),
  not the client's version: never use it here.

**Open points.**

- The fixture version for the auth screens: "0.1.0" (matches About's fixture) recommended; alternative "0.9.4" (the
  version the Electron pairs were taken from).

**Size.** small.

---

## T-12. Nocturne's info toast colour

**Decided.** HANDOFF §6 a22: "**T-12** Nocturne's info toast gets a cooler colour, clearly apart from the warning's
orange: show him a capture before it lands." The brief: a soft blue or lilac that fits Nocturne's plum palette.

**Today.**

- A toast's colour by severity: `toast_card` (`gpui-client/crates/decibell-ui/src/toast.rs:322-328`): error `color_error`, warning
  `color_warning`, **info `color_accent_bright`** (`:326`), success `color_success`. The colour fills the 20 px
  badge (glyph cut out in `color_bg_primary` in dark themes, `:329-333`), tints the card
  (`mix(color_bg_secondary, tone, 0.06)`, `:335`) and outlines it (info at 58 % opacity, `:336-340`).
- No info token exists in any theme (`gpui-client/crates/decibell-theme/src/generated.rs`, `native.rs`). Per theme, info is: Pure
  Black #93c2f2 (blue, `native.rs:249`), OLED the same (it inherits `..PURE_BLACK`), Nocturne **#efd093** (gold,
  `generated.rs:355`), Matinee #5e2974 (purple). Warning: Nocturne **#f7a062** (`generated.rs:362`), Pure Black
  #e5c07b, Matinee #a8591a. Nocturne's info and warning are 15° of hue apart (gold 40°, orange 25°).
- Toasts appear in the capture set's screens `toasts-main` (one of each severity over #general) and
  `toasts-dialog` (over Go Live), both built in `gpui-client/crates/decibell-app/src/capture_screens.rs:14-51`; the info toast
  there is "A new version is ready / Decibell 0.9.5 is downloaded. / Restart" (`:27`).

**Change.**

- A new native token, **info**: the colour of an info toast. Nocturne: the owner's pick among the candidates below;
  every other theme: its `color_accent_bright` (unchanged).
- Candidates (on Nocturne's toast: card fill `mix(#15121a, tone, 6 %)`, glyph #0f0d13; contrast computed with the
  WCAG formula):

  | candidate | hue | badge on the card | glyph on the badge | outline (58 %) on the card | where it comes from |
  |---|---|---|---|---|---|
  | **#bdbcfd** lilac | 241° | 9.38:1 | 10.83:1 | 4.07:1 | Nocturne's `--color-name-7` (`generated.rs`, NOCTURNE `color_name_7`) |
  | #8dccf9 soft sky blue | 205° | 9.68:1 | 11.16:1 | 4.13:1 | Nocturne's `--color-name-6` |
  | #a3b1f7 periwinkle | 230° | 8.15:1 | 9.37:1 | 3.63:1 | between the two |
  | (today) #efd093 gold | 40° | 11.15:1 | 12.98:1 | 4.65:1 | `color_accent_bright` |
  | (warning) #f7a062 orange | 25° | 8.15:1 | 9.34:1 | 3.62:1 | `color_warning` |

  All three are far in hue from warning (25°), error (356°) and success (148°; the sky blue is the closest, 57°
  away). The title text (#f7f6fa) on the card stays above 15:1.

**Where and how.**

1. `gpui-client/crates/decibell-theme/src/native.rs`: `pub const NOCTURNE_INFO: Color = Color(0xbdbc_fdff);` (or the chosen value),
   with a doc line (T-12).
2. `gpui-client/crates/decibell-theme/src/lib.rs`, beside T-6's `track()`:
   `pub fn info(self) -> Color { match self { ThemeId::Nocturne => native::NOCTURNE_INFO, _ => self.palette().color_accent_bright } }`.
3. `gpui-client/crates/decibell-ui/src/theme.rs`: `pub color_info: Hsla` on `Theme`, `hsla(id.info())` in `Theme::new`.
4. `gpui-client/crates/decibell-ui/src/toast.rs:326`: `ToastSeverity::Info => theme.color_info`.
5. Captures for the owner, before landing (from `gpui-client/`, the build command of `docs/captures.md`
   "Regenerate"):
   ```sh
   CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
     tools/heavy.sh cargo build --locked --release -p decibell-app --features capture --bin decibell-capture
   target-nolto/release/decibell-capture --screen toasts-main --theme nocturne --out <dir>/toasts-main-nocturne-<candidate>.png
   target-nolto/release/decibell-capture --screen toasts-dialog --theme nocturne --out <dir>/toasts-dialog-nocturne-<candidate>.png
   ```
   once for today's gold and once per candidate (change the constant, rebuild: only `decibell-theme` and what
   depends on it rebuilds), into a work directory such as `~/.cache/decibell-dev/captures/t12/`. Show him the four
   `toasts-main` pictures side by side (crop to the toast stack if you like); land only the one he picks. If a1
   lands first, the captures show the toasts at their new place, which is what he will see.

**Tests.**

- New unit test in `decibell-theme`: `info_is_apart_from_warning`: in every theme the hue of `info()` differs from
  `color_warning`'s by at least 60°, and outside Nocturne `info() == palette().color_accent_bright`.
- Must pass: `tests/theme_screens.rs` (the new colour is no theme's `--color-bg-*`), `kit-toast-input`, the toast
  unit tests.
- By eye: the captures above; c1 on his desktop.

**Documents.** `docs/FEATURES.md` row "Toasts" (line 177): "info in the theme's info colour (Nocturne: lilac /
the chosen value; elsewhere the accent)". `gpui-client/PARITY.md` 9.3 and 9.15: T-12 no longer missing.
`gpui-client/HANDOFF.md` §6 a22: T-12 built, with the picked value. `gpui-client/docs/audit2-themes.md` T-12
(line 35): "Fixed (owner's pick)". `gpui-client/docs/captures.md`: the Nocturne toast pictures if the set is
regenerated.

**Traps.**

- The owner asked to see it first: the constant lands only after his pick.
- Don't change `color_accent_bright`: it is Nocturne's accent everywhere else (links, the crash and sign-in banners'
  text, the LinkButton).
- The outline opacity for info (0.58, `toast.rs:339`) is lower than the others; keep it unless the capture shows
  the lilac outline too faint.

**Open points.** Which candidate: recommended **#bdbcfd** (lilac: closest to the plum palette, farthest from both
warning and success); #8dccf9 if he wants an unmistakable "info blue".

**Size.** small (plus one round of captures with the owner).

---

## T-14. Remove the DARK / LIGHT badges

**Decided.** HANDOFF §6 a22, his words: "Remove those badges." (the DARK / LIGHT badges on the theme cards of
Settings → Appearance).

**Today.**

- `theme_card` (`gpui-client/crates/decibell-settings/src/tabs/appearance.rs:112-204`): `mode` is "OLED" for Pure Black (OLED),
  else "DARK" / "LIGHT" by `ThemeId::mode()` (`:133-139`); the card's bottom row (`:185-202`) is a `justify_between`
  row with the name (truncated, `:192-196`) on the left and the badge (9.5 px Meta label on `surface_hover`,
  `:197-201`) on the right.
- The card is a fixed 132 px column (`:169-170`): preview 76 px, the name row pushed to the bottom by `mt_auto`
  (`:187`).
- `ThemeMode` is imported only for the badge (`:17`); `FontRole` is used elsewhere in the file (`:248`, `:347`).
- Nothing tests or captures the badge text: a search for "DARK", "LIGHT", "OLED" in crates, tools and docs finds
  only these lines. The capture set mentions it (`gpui-client/docs/captures.md`, `settings-appearance` paragraph,
  "The name / badge row is T-14").

**Change.** No badge on any theme card. The card's bottom row holds only the theme's name, left-aligned, truncated
if it doesn't fit the card's width; the card keeps its size and everything else.

**Where and how.**

1. `appearance.rs:133-139`: delete `mode`.
2. `appearance.rs:185-202`: replace the row with
   `.child(div().mt_auto().min_w_0().child(Label::new(id.display_name()).size(13.).weight(500.).color(theme.color_text_primary).truncate()))`.
3. `appearance.rs:17`: drop `ThemeMode` from the import.

**Tests.**

- Must pass: self-tests `themes`, `settings-appearance-apply` (PARITY 9.3), `tests/theme_screens.rs`
  (`settings-appearance` in four themes); the theme cards' probes `theme-card:<id>` (`:181`) are unchanged.
- No new test needed; a capture of `settings-appearance` in the four themes for the record (the T-5 / T-14 Electron
  pair will differ by one more element).

**Documents.** `docs/FEATURES.md` row "Settings → Appearance" (line 165): "theme cards show the preview and the
name". `gpui-client/PARITY.md` 9.3: remove T-14 from "Missing". `gpui-client/HANDOFF.md` §6 a22: T-14 built.
`gpui-client/docs/audit2-themes.md` T-14 (line 37): "Fixed (removed)". `gpui-client/docs/captures.md`: the
`settings-appearance` note. `gpui-client/docs/electron-quirks.md`: a new entry ("Differs: no mode badge").

**Traps.** Keep the row `min_w_0` so a long name truncates instead of widening the grid cell (two cards per row,
`appearance.rs:307-310`).

**Open points.** The "OLED" badge on Pure Black (OLED) is the same element (`:134`): recommended to remove it too
(the name already says "(OLED)"); alternative: keep only that one.

**Size.** small.

---

## a15. The last few large animations stay encoded

**Decided.** HANDOFF §6 a15: "GIFs and WebPs over 4 MiB that were just shown are kept within a fixed budget (he was
shown "for example 32 MiB in total, oldest dropped first"), so a scroll back plays at once."

**Today.** (All in `gpui-client/crates/decibell-chat-content/src/pictures/mod.rs` unless noted.)

- Two byte-bounded LRUs, memory only (module doc `:13-17`): encoded files `ENCODED_BUDGET` 8 MiB (`:54`), items over
  `MAX_ENCODED_ITEM_BYTES` 4 MiB never kept (`:55-56`; `Encoded::insert` `:1539-1554` returns early for them);
  decoded pictures 12 MiB while some list wants media, 4 MiB otherwise (`:57-62`, `decoded_budget` `:430-436`,
  `evict` `:857-886`). Local files over 4 MiB handed over by the app wait in `local_oversized` (at most 4,
  `:407-421`) until their first decode takes them (`:634-636`).
- Animations: a decode of a GIF or WebP with a second frame gives a still (frame 0) and a `FrameSource`
  (`decode_any`, `:1485-1510`). `FrameSource` owns the encoded `Bytes` (`gpui-client/crates/decibell-chat-content/src/pictures/anim.rs:41-49`,
  private field `bytes`). Frames are kept while they fit `ANIM_KEEP_BUDGET` 8 MiB per animation, else decoded as
  they play (`:106-107`, `frame_decoded` `:1359-1386`).
- Off screen (not `visible`, or the window hidden), `suspend_anim` (`:1063-1114`) drops the `FrameSource` (with its
  bytes) and every kept frame but frame 0. On return, `reopen_anim` (`:1116-1178`) looks in `encoded`
  (`:1117`); a file over 4 MiB isn't there, so it fetches the whole file again (`:1144-1177`), and even then
  `encoded.insert` drops it (`:1164`). Frame 0 shows meanwhile; the animation moves only once the fetch ends. If the
  decoded entry itself was evicted meanwhile, `queue` (`:633-648`) fetches too.
- Sign-out: `clear` (`:918-942`) would reset the caches, but nothing in the app calls it (see the top of this file).

**Change.**

1. A third byte-bounded LRU, **large animations**: the encoded files over 4 MiB of pictures that decoded as an
   animation (a GIF or WebP with more than one frame), any source (attachments, GIF links, link previews, local
   files). Budget **32 MiB** in total; least recently shown dropped first. A single file over 32 MiB is never kept
   (as today).
2. "Shown" refreshes an entry: its decode (any box size) and every reopen after it was off screen.
3. A large animation scrolled back into view (or shown again after its decoded entry was evicted) whose file is in
   the store plays without any fetch: frame 0 at once (as today) and the next frame as soon as it decodes in the
   background.
4. Large stills (a 5 MiB PNG, a one-frame GIF or WebP) are not kept (unchanged).
5. Dropped: past the budget (oldest first); when the source is refused as too large; at sign-out. Not dropped on
   leaving a channel, on switching views or while the window is hidden (see Open points).
6. Memory only, nothing on disk (CLAUDE.md: attachment images are not cached across restarts).

**Where and how.**

1. `mod.rs:50-56`: add `pub const LARGE_ANIM_BUDGET: usize = 32 << 20;` with a doc comment (a15). Update the
   module doc's "Memory" bullet (`:13-17`): three LRUs.
2. `Encoded` (`:1512-1555`): add `budget: usize` and `max_item: usize` fields and a constructor
   `Encoded::with_limits(budget, max_item)`; `insert` uses `self.max_item` (`:1541`) and `self.budget` (`:1548`).
   Replace `Encoded::default()` at `:332` and `:933` with `Encoded::with_limits(ENCODED_BUDGET, MAX_ENCODED_ITEM_BYTES)`
   (or keep `Default` for that and add the constructor for the new one).
3. `Pictures` (`:273-304`, init `:327-354`): field `large_anims: Encoded` =
   `Encoded::with_limits(LARGE_ANIM_BUDGET, LARGE_ANIM_BUDGET)`.
4. `anim.rs:41-49`: `pub fn bytes(&self) -> &Bytes { &self.bytes }` on `FrameSource`.
5. **Keep** in `decoded()` (`:795-797`), where the animation is created and its `FrameSource` is in hand:
   ```rust
   if let Some(source) = decoded.anim {
       if source.bytes().len() > MAX_ENCODED_ITEM_BYTES {
           self.large_anims.insert(key.source.clone(), source.bytes().clone()); // shares the buffer
       }
       self.anims.insert(key.clone(), Anim::new(source, picture, decoded.first_delay));
   }
   ```
   and in `reopen_anim`'s fetch path (`:1161-1165`): when `bytes.len() > MAX_ENCODED_ITEM_BYTES`, insert into
   `large_anims` instead of `encoded` (it is an animation: it had an `Anim`).
6. **Read** it wherever `encoded` is read: `reopen_anim` `:1117`
   (`self.encoded.get(&key.source).or_else(|| self.large_anims.get(&key.source))`; `get` also refreshes recency);
   `queue` `:638`; `pump` `:658`; `fetch_now` `:389` (a Save or Copy of a large GIF then needs no fetch either).
7. **Drop** it: `refuse` `:829-830` (`self.large_anims.remove(source)`); `clear` `:933-934`.
8. **Wire sign-out**: in `gpui-client/crates/decibell-chat-content/src/lib.rs` `install` (`:97-115`), observe `model.auth` (as
   `gpui-client/crates/decibell-chat-content/src/transfers/mod.rs:84` does) and, when it is no longer authenticated, call
   `pictures.update(cx, |p, cx| p.clear(cx))`. This makes `clear`'s documented behaviour true for all three caches.
9. Accessor for tests and the measurements: `pub fn large_anim_bytes(&self) -> usize`. Leave `bytes()` (`:424-426`)
   as it is (its callers compare it with `ENCODED_BUDGET`, `gpui-client/crates/decibell-chat-content/src/selftests.rs:980-998`).

**Tests.**

- Change `off_screen_gif_releases_source_and_kept_frames_and_restarts`
  (`gpui-client/crates/decibell-chat-content/src/pictures/tests.rs:500-577`): its last part ("Oversized GIF … still restarts cleanly
  via refetch", `:557-576`) now asserts `fake.asked` unchanged after the scroll back ("reopened from the large
  animations"), `large_anim_bytes()` equal to the file's length, and still `!encoded.map.contains_key` (`:563`).
- Must pass: `two_tier_decoded_and_encoded_budgets_have_no_large_item_bypass` (`tests.rs:580-631`; its oversized
  PNG is a still and stays out of every cache), `an_animation_plays_only_while_visible` (`:419`),
  `single_frame_vs_multi_frame_gif_peek` (`:478`), `a_picture_over_the_caps_is_its_own_state_and_never_fetched_again`
  (`:183`), the scroll and decode-slot tests.
- New unit tests (same file; `padded_bytes(gif(3), n)` at `:469` makes large animations):
  - `large_animations_are_kept_within_their_budget_oldest_first`: eight 5 MiB GIFs shown and scrolled away in turn:
    `large_anim_bytes() <= LARGE_ANIM_BUDGET`, the last six are kept, showing the first again fetches, showing the
    last again doesn't.
  - `a_large_still_is_not_kept_with_the_animations`: a 5 MiB one-frame GIF and a 5 MiB PNG: `large_anim_bytes() == 0`.
  - `an_animation_over_the_whole_budget_is_not_kept`: a 33 MiB GIF: not kept; a scroll back fetches it (today's
    behaviour).
  - `clear_and_refuse_forget_the_large_animations`.
  - In `gpui-client/crates/decibell-chat-content/src/lib.rs` (or the pictures tests): sign-out calls `clear` (auth store flips to
    signed out → `large_anim_bytes() == 0`, `bytes() == (0, 0)`).
- Self-tests: `content-cache-bound` (`gpui-client/crates/decibell-chat-content/src/selftests.rs:39-42`, check `:960-1000`): log the
  large store and assert it is ≤ `LARGE_ANIM_BUDGET` after leaving. Extend `content-gif` (`:44-47`, an uploaded GIF
  on the local stack) or add `content-gif-large`: upload a GIF padded past 4 MiB, scroll it away and back, and check
  with `FetchLog` (`mod.rs:1429-1442`) that the scroll back fetched nothing and the animation advanced.
- Nothing audible.

**Documents.** `docs/FEATURES.md` row "Attachments" (§6, line 110): "Native client: the files of the last large
animations shown (GIF / WebP over 4 MiB) are kept in memory up to 32 MiB, oldest first, so scrolling back plays
them without downloading again; nothing is kept on disk or across a sign-out." `gpui-client/PARITY.md` 6.6
(line 120): drop "Missing: a15", add the new tests. `gpui-client/HANDOFF.md` §6 a15 (line 1792): built.
`gpui-client/docs/audit2-b.md` B-18 (line 215): outcome. HANDOFF §5 or the module doc: the `Pictures::clear` wiring.

**Traps.**

- **Insert at decode, not at suspend.** While an animation plays, its `FrameSource` is moved into the background
  decode task (`prefetch_frame`, `mod.rs:1291`: `anim.source.take()`), so at `suspend_anim` time `anim.source` is
  often `None` and its bytes can't be reached.
- **No double memory.** `Bytes` is reference-counted: the store and a playing `FrameSource` share one buffer, so
  the store adds memory only for animations that are off screen. Never copy the bytes into the store.
- **What the budget counts.** `len()` of each `Bytes`. A `Bytes` made from a `Vec` with spare capacity
  (`gpui-client/crates/decibell-chat-content/src/pictures/fetch.rs:75`, `Bytes::from` of `fetch_all`'s result) can hold more than
  its length; check that `fetch_all` returns an exactly sized buffer, or the real figure can exceed 32 MiB.
- **The other budgets don't change.** `ANIM_KEEP_BUDGET` (decoded frames per animation) and the off-screen release
  of frames and of the `FrameSource` (`suspend_anim`) stay exactly as they are: the decoded frames are what is large
  in memory; only the encoded file is kept. The decoded budgets (12 / 4 MiB) count decoded pixels and are not
  affected.
- **Resources**: no timers, nothing per frame; one LRU operation per decode or reopen.
- **Memory-only rule**: no file, no persistence; a sign-out must empty it (step 8, which today is missing for every
  cache).

**Open points.**

- Budget 32 MiB, as he was shown (recommended). Per-file cap = the budget (a file over 32 MiB isn't kept);
  alternative: a 16 MiB per-file cap so the store always holds at least two.
- Dropping it when no list wants media (leaving every channel and DM, as the decoded cache drops to its idle tier)
  or while the window is hidden: recommended **no**; the decision is about scrolling back, the store is bounded, and
  a return to the channel benefits too. If the idle memory measurement (target ≤ 114 MB, HANDOFF §4) suffers, drop
  it to nothing when no list wants media.
- Worst case this adds: **32 MiB** of encoded bytes held only by the store (large animations off screen), on top
  of today's ceilings (8 MiB encoded, 12 MiB decoded unpinned while active, 8 MiB of frames per playing animation,
  and up to four local oversized files). While those animations are on screen it adds nothing (shared buffers).

**Size.** medium: one new LRU instance and about a dozen small edits in one module, the sign-out wiring, four unit
tests and a self-test.
