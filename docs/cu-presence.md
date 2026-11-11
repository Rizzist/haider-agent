# Computer-use presence: "Haider is controlling …" and Stop

Owner request (2026-09-24): when Haider drives a screen, phone or browser, the
human must **see** it and be able to **stop** it, the way ChatGPT/Codex agent
mode does (Chrome's `"ChatGPT" started debugging this browser · Cancel` bar,
a coloured agent tab group, a visible agent pointer).

This document is the design and the integration contract. Code:

| Piece | Location |
| --- | --- |
| Platform-neutral state machine, wire vocabulary, overlay art | `crates/haider-tools/src/presence.rs`, `presence/art.rs` |
| macOS overlay helper | `crates/haider-tools/src/presence/overlay_macos.rs` |
| Windows overlay helper | `crates/haider-tools/src/presence/overlay_windows.rs` |
| Linux notification helper (X11 and Wayland) | `crates/haider-tools/src/presence/overlay_linux.rs` |
| Daemon controller, renderers, Stop → cancel | `crates/haider-daemon/src/cu_presence.rs` |
| Dispatcher hooks (computer/mobile routes, run end) | `crates/haider-daemon/src/worker.rs` (`cu_presence` field) |
| APK ↔ daemon frames | `crates/haider-daemon/src/mobile_transport.rs` (`presence.stop`, `presence.end`) |
| Android overlay, chip, notification | `android/app/src/main/java/ai/diffforge/haider/service/presence/` |
| TUI header chip | `crates/haider-tui/src/projection.rs` (`cu_presence`), `render.rs` |
| Browser extension (webextract-2) | `browser/haider-presence-extension/` |

## 1. What "Haider is controlling" means

Presence is **run-scoped** and keyed by `session_id/run_id` (one dispatcher per
accepted run).

* **Appears** on the run's first CU action on a surface: any `computer`
  action (observation included, so a screenshot-only run is still visible),
  or any `mobile` action that operates the phone's screen (not `sms_read` /
  `list_apps`).
* **Follows** every later action: the agent pointer animates to the target
  and marks clicks (ring), drags, scrolls and typing (caption).
* **Disappears** when the run ends (completed, errored or cancelled — the
  dispatcher's `close_effects`), when Stop is pressed, or after
  `CU_PRESENCE_IDLE_SECS` = **30 s** without a CU action (never while an
  action, e.g. a 60 s `wait`, is still in flight). The next action re-shows
  it. The constant lives in `haider_protocol::computer` and is mirrored by the
  TUI and the Android controller (`CU_PRESENCE_IDLE_MS`).

Surfaces are tracked per run. One run may drive several surfaces (for
example a desktop screenshot, then a phone tap): Stop on ANY surface that run
uses stops the whole run and retires every indicator only that run needed,
and run end retires all of them. Idle expiry is per surface. A different run
that only uses another surface is not affected.

## 2. Stop, end to end

```
human clicks Stop (desktop badge | phone chip/notification | Chrome infobar Cancel)
  → surface emits {"event":"stop"}            (desktop helper stdout / APK push / extension message)
  → CuPresence::stop(surface)                  (haider-daemon/src/cu_presence.rs)
      1. PresenceMachine::stop marks every active lease on that surface stopped
      2. the in-flight action's cancel token is flipped at once
         (ComputerCancelToken / MobileCancelToken → the backend aborts typing,
          waits, gestures between batches)
      3. the run's stop hook submits TurnCancelCommand
         {command_id:"cu-presence-stop-<run>", reason:"cu-presence-stop"}
         via SessionHub::cancel_internal_turn — the same receipt-backed
         cancellation authority as the TUI's ESC (`turn.cancel`); it
         cancels only the run that holds the lease (the main thread's run
         or one subagent's run), and that run's own subagents keep running
         (owner decision 2026-09-25)
      4. the surface shows "…" then hides
  → core cancels the turn → dispatcher close_effects(cancelled=true)
      → emergency_stop releases held buttons, broker journals EffectOutcome::Cancelled
      → PresenceLease::end(cancelled)
```

The provider can race ahead and request another action between the
in-flight cancel and the turn cancellation landing. Such an action is refused
right after authorization, before preflight and dispatch (the same shape as a
failed preflight), and an action already past that point is refused before
`execute` (`PresenceRefusal::Stopped` → journaled `Cancelled`); either way
nothing of a stopped run reaches the OS. A new run may control the surface
again.

**Race hardening (3-repair).**
* Stop flips the in-flight action's cancel token *before* releasing any pending
  pointer acknowledgement, and an action re-checks `is_stopped` after its ack
  wait, so a click parked on its ack can never be posted after Stop.
* A Stop-refused action waits, bounded to 10 s, for the turn cancellation
  Stop submitted, and only then settles as a `Cancelled` tool result.
  Returning straight away would hand the provider a `Cancelled` result and
  start another model round (an extra request, possibly further actions)
  before a slower cancellation commit lands
  (`slow_cancel_commit_still_settles_a_stop_refused_action_as_cancelled`).
  This is not a hang cause: the route already maps `Err(Cancelled)` to a
  `Cancelled` tool result. (Correction to 3-repair, which misattributed the
  `cancelling` hang to this path; the hang was the journal/actor race below.)
* The first capture of a run is concealed too: until a helper's `Ready`
  arrives, the daemon treats its UI as capturable (the Conceal is queued on
  stdin after `Show`; an excluded helper just acks it).
* Capture conceal is owned per surface, not per call: every model-facing
  capture takes a hold on the surface (synchronously, before it awaits the
  helper's ack), the first hold sends `conceal` and the last one to retire
  sends `reveal`. Overlapping captures from different sessions therefore
  never reveal each other's capture, and a capture cancelled while waiting
  for the ack (Esc, Stop) still releases its hold, so another session that
  keeps the surface gets its indicator and Stop back. A renderer recreated
  while a capture holds the surface receives `Conceal` before its first
  `Show` or `Pointer`; a renderer that rejects `Conceal` is retired.
  The capture waits only for the acknowledgement of its current `Conceal`
  sequence and the Ready receipt from the same current renderer. Replacing
  a helper restarts its readiness check, but cannot extend a capture's
  verification deadline beyond the combined 2 s startup and 600 ms
  acknowledgement allowance.
  Ready and Ack receipt times govern even if the async waiter resumes late;
  a retired request cannot authorize or fail its replacement.
  Duplicate Ready messages cannot change the first receipt time or the
  current helper's capture-exclusion decision.
  Late, duplicate, unsent and retired-renderer acknowledgements
  cannot release a later capture, and old sequences are removed when a new
  conceal is sent. Conceal sequence rollover stays in its reserved high
  range, away from pointer acknowledgements. A typed `conceal_failed` event,
  a helper death, or an ack timeout refuses the capture before backend execute.
  The hold ends immediately when
  the screenshot or inspect backend returns, before image admission,
  journaling and observation work.
* Helpers keep a concealed state until `reveal`: the Windows fallback (and
  macOS evidence mode) never re-show the pointer, ring or badge from an
  animation frame, a `Show`, or a badge relocation while concealed.
  The Linux helper likewise records Show labels and Pointer bodies without
  posting notifications during conceal. Reveal posts a deferred Show/Pointer
  update once, but a capture-only Reveal does not re-post on Linux. Hide
  leaves nothing to restore. Stop actions already queued for a closed
  notification still reach the daemon during conceal; a Show label refresh
  does not re-arm a Stop in the same notification generation.
* Pre-existing turn-cancel race, fixed at the source: when a cancellation
  (Stop *or* Esc) is committed while a just-finished tool's result is being
  settled, the journal refuses the settlement ("durably cancelling; only
  Cancelled may follow"). The actor used to route that refusal to `Errored`,
  which the journal also refuses, stranding the run in `cancelling` until
  daemon shutdown. The refusal now carries
  `details.durable_run_state = "cancelling"` and the actor settles it as
  `Cancelled`.

**Focus.** Stop never needs keyboard focus and never takes it from the app
being driven: the macOS badge is a non-activating `NSPanel` owned by an
accessory (no Dock icon) process; the Windows badge answers
`WM_MOUSEACTIVATE` with `MA_NOACTIVATE`; the Android chip is
`FLAG_NOT_FOCUSABLE`; the Chrome infobar is browser chrome. Esc in the parent
TUI session cancels that session's turn. In a subagent
transcript, Esc returns to the parent without cancelling either run; use the
fleet's confirmed Destroy action (`agent.cancel`) to cancel one child. The
desktop badge Stop applies to every live run
that used that desktop surface, including subagents, regardless of which
transcript the TUI is viewing. A child can also be stopped with
`haider agent cancel <parent-session> <agent>` (or `--all` for all children).
For configured headless runs, `haider run --stop <run-id>` stops that run and
its subagents.

**The agent cannot press its own Stop.** Every mouse event Haider synthesises
carries `SYNTHETIC_INPUT_TAG` (macOS `kCGEventSourceUserData`, Windows
`dwExtraInfo`); overlay helpers ignore a Stop click carrying it. In addition,
before any pointer-input action the overlay moves the badge to the opposite
screen edge if the target is within 28 pt of it, and acknowledges the pointer
command; the daemon waits for that ack for at most `POINTER_ACK_TIMEOUT`
(250 ms) so the real click lands under the drawn arrow but a slow or dead
overlay can never block control. Android has no event tagging for
accessibility gestures, so the chip always relocates away from a tap/swipe
target before the gesture is dispatched.

## 3. Desktop overlay

`haiderd` re-executes itself as `haiderd --cu-presence-overlay` (no new
release member, installer entry or signing identity). The daemon spawns it on
the first `Show`, speaks line-delimited JSON on stdin/stdout, and closes stdin
on the final `Hide`; stdin EOF (including daemon death) makes the helper exit,
so an orphaned indicator is impossible. `HAIDER_CU_PRESENCE=0` disables the
overlay (headless/CI); `HAIDER_CU_PRESENCE_HELPER=/abs/path` selects another
helper. A test binary embedding the daemon never spawns one.

The surface enum lives in `haider_protocol::presence` and is re-exported by
`haider_tools::presence` for renderer consumers. The TUI uses the same type.

Wire (`haider_tools::presence`):

```json
{"op":"show","surface":"screen","label":"Haider is controlling this screen"}
{"op":"pointer","surface":"screen","seq":7,"mark":"click","point":{"x":812.0,"y":344.5}}
{"op":"stopping","surface":"screen"}
{"op":"hide","surface":"screen","reason":"run_ended|cancelled|idle|stopped"}
```
```json
{"event":"ready","platform":"macos","capture_excluded":true}
{"event":"ack","seq":7}
{"event":"conceal_failed","seq":7,"message":"…"}
{"event":"stop"}
{"event":"error","message":"…"}
```

`point` is in global desktop coordinates with a top-left origin (Quartz
points on macOS, virtual-screen pixels on Windows), produced by the backend's
own `presence_point` mapping from the delivered screenshot pixel, so the
arrow lands exactly where the input will. Both desktop backends use the same
action-point selector: click, move, inspect and scroll use their coordinates;
a drag marks its destination (the native gesture still starts at `from`).
Coordinate-less clicks, button down/up, keys, typing and waits keep the last
pointer position, and observation without coordinates adds no new point.

The art (gold arrow with dark outline and white halo, click ring, dark pill
badge with red live dot and red **Stop** button) is rasterised once in
`presence/art.rs` and shared by all desktop renderers.

### Screenshot exclusion (the model's view is unaffected)

| Platform | Mechanism | Deterministic? |
| --- | --- | --- |
| macOS | every panel sets `NSWindowSharingNone`; the backend captures with `CGDisplayCreateImage`, which omits sharing-none windows | verified live only on macOS 26 (Darwin 25.6); this is not proof for earlier macOS releases: with the overlay on screen (window server lists it at level 1000, sharing state 0) the model-facing CAS image contains neither pointer nor badge, and `screencapture` omits it too |
| Windows | `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on every overlay window (Windows 10 2004+); if refused, `SW_HIDE` on all three, `IsWindowVisible` checks, and a bounded `DwmFlush` before ack | fallback cross-compiled and unit-tested; native Windows capture remains unverified |
| Linux | no pointer overlay; the notification popup is concealed (closed) around each model-facing capture (below) | no — best effort, see below |
| any helper reporting `capture_excluded:false` | the daemon sends `conceal` before each `screenshot`/`inspect` and allows ≤ 2 s for a cold helper to report Ready, then waits ≤ 600 ms for conceal verification; missing or failed verification refuses capture | fail closed on verification failure |

Capture admission also waits for every earlier renderer of that surface to
finish retiring. A new helper's Ack, an excluded replacement, or the absence of
a current helper cannot certify that an older helper has disappeared. Cleanup
runs outside the presence lock; its receipt time must fall within that caller's
bounded capture window. A late or missing receipt refuses that capture, and
cancelling the wait releases its hold without failing a newer holder.

Native helper retirement is confirmed after the child is reaped. Linux
notifications belong to the notification server, so the helper exits
successfully only after closing and settling its notification. A forced or
failed Linux cleanup cannot certify absence; the running daemon continues to
refuse captures. A failed or untrackable Notify reply also leaves cleanup
unconfirmed, because the server may already have posted a notification.
This does not add physical Linux compositor verification.

The overlay is click-through everywhere except the badge (`ignoresMouseEvents`
/ `WS_EX_TRANSPARENT`).

Because sharing-none also hides the overlay from every screenshot and screen
recording (that is the point), documenting what the human sees needs
`HAIDER_CU_PRESENCE_EVIDENCE_CAPTURABLE=1`, an evidence-only switch that uses
`NSWindowSharingReadOnly` and reports `ready.capture_excluded=false`. In this
mode the helper disables AppKit animations, orders all three panels out,
flushes the layer transaction, checks their window numbers against the
window server's on-screen list, and waits for a display refresh before acking.
Failure is reported as `conceal_failed`; production keeps sharing-none.

### Linux

* **Wayland**: a client cannot create a global always-on-top surface or know
  global coordinates. `wlr-layer-shell` exists on wlroots compositors and KDE
  but not GNOME, and the xdg-desktop-portal ScreenCast stream the backend
  captures offers no per-surface exclusion, so a layer-shell pointer would
  appear in the model's screenshots.
* **X11**: an override-redirect window is easy to draw, but X11 has no
  capture-exclusion primitive: the backend's `GetImage` of the root window
  would include it. Hiding it around each capture relies on other clients
  repainting exposed areas in time and is not deterministic.
* **Implemented fallback (both)**: a resident desktop notification
  (`org.freedesktop.Notifications`) titled "Haider is controlling this
  screen", updated with the latest action.
  * The helper calls `GetCapabilities` first. Actions are optional in the
    freedesktop spec: only when the server advertises `actions` does the
    notification carry a **Stop** button (wired to the same Stop path). When
    it does not, the notification body says how to stop instead: for a configured
    headless run, `haider run --stop <run-id>` stops it and all
    its subagents; in the TUI, press Esc if its main thread controls the
    screen; for a subagent, use `haider agent cancel <parent-session> <agent>`.
    The headless stop API requires a configured headless run: an interactive,
    messaged or monitor-woken run id does not necessarily have that record.
    Named agent cancellation covers its later runs too. The helper reports `ready.platform =
    "linux-notification-no-actions"` and logs the degraded state. The TUI
    header's `esc stop` chip is shown while the main thread drives the
    screen; Esc does not stop a subagent.
  * Screenshots: the popup is an ordinary window. The helper reports
    `capture_excluded:false`, so the daemon asks it to `conceal` before every
    model-facing `screenshot`/`inspect`: it closes the notification, waits
    200 ms for the desktop to retire an actually closed popup, then acks.
    A capture-only `reveal` never re-posts it, so a screenshot burst announces
    presence once and only the first shot pays that settle delay. A new
    non-observation action (or a Show/Pointer received while concealed) can
    post a new notification. Stop remains in the TUI while the notification
    is absent. A close error or timeout sends `conceal_failed` and refuses the
    capture. This is best effort: a desktop that animates the popup out more
    slowly, or keeps closed notifications on screen, can still leak it into a
    capture; the model then sees Haider's own notification (not user data).
    The notification is also briefly absent from the list during a capture.
    Stop still works across that close: the helper keeps every notification
    id posted since `show` live until `hide`, so a Stop pressed on a popup
    that was closed for a capture (its `ActionInvoked` still queued on the
    bus) reaches the run, while an id from an earlier presence never stops a
    later one (`LinuxStopRouter`).
* **What Linux guarantees**: a visible "Haider is controlling this screen"
  notification (on a desktop with a notification server), a Stop that reaches
  the run from the notification when the server supports actions. Otherwise
  use the CLI (`haider agent cancel <parent-session> <agent>` or `--all` for
  subagents; `haider run --stop <run-id>` for a headless run), or Esc while
  viewing the parent session's turn. Absence from model screenshots is
  best-effort. There is **no agent pointer** on Linux. The real helper is
  exercised against a fake D-Bus notification server; no
  compositor or physical Linux desktop exclusion is proven by that test.

## 4. Android

`HaiderAccessibilityService` attaches `AccessibilityPresenceOverlay`:

* a full-screen `TYPE_ACCESSIBILITY_OVERLAY` layer (`FLAG_NOT_TOUCHABLE`)
  drawing the same gold arrow, caption and tap ripple at each
  `a11y.tap`/`a11y.swipe` target;
* a "Haider is controlling your phone · Stop" chip (`FLAG_NOT_FOCUSABLE`)
  that relocates away from gesture targets;
* an ongoing low-importance notification with a **Stop** action
  (`PresenceStopReceiver`, non-exported, `:daemon` process). Without
  `POST_NOTIFICATIONS` the chip remains the Stop affordance.

`CuPresenceController` (pure Kotlin) mirrors the machine: every capability
request that operates the screen raises/refreshes it; `presence.end` from the
daemon or 30 s of silence retires it. Stop hides it, latches mutating requests
off (`rejected: stopped_by_user`) until `presence.end` or 10 s, and emits
`{"type":"presence.stop"}` as an APK push; the daemon routes that push to
`CuPresence::stop(Phone)`. Whenever the phone indicator hides (run end,
idle, or Stop from any surface) the daemon sends the `presence.end` request
(old APKs answer `unsupported_request`, which is ignored); a stopped run can
start no further actions on the daemon side regardless of the APK latch.

Capture exclusion: MediaProjection records accessibility overlays, so the
`screen.capture` handler runs the capture inside
`CuPresence.withOverlayHidden`: both overlay views go `INVISIBLE`, the helper
waits two vsyncs plus the view's frame-commit callback (API 29+, bounded to
250 ms because a commit callback is not guaranteed for an invisible view),
and only then does `ScreenCaptureService` create its virtual display. The
sequencing lives in `shieldCapture`, which restores the views in `finally`
under `NonCancellable`, so cancelling at any point (while hiding, during the
frame wait, during the capture) can never strand an invisible chip. The views are restored
afterwards. On the 16 KiB/API 35 targets this is a ~2–3 frame hide.

Transport note: the only APK capability transport in the tree today is the
legacy Termux `TransportClient`, which forwards `CuPresence.stops`. The
standalone APK-side `mobile.sock` client does not exist yet; when it lands it
must forward `CuPresence.stops` the same way (one line).

## 5. Browser (contract for webextract-2)

**Decision: attach through the `chrome.debugger` extension API, not a CDP
remote-debugging launch.**

* `chrome.debugger.attach` makes Chrome itself show
  `"Haider" started debugging this browser  [Cancel]` — un-spoofable browser
  chrome, exactly the owner's reference, and Cancel is a native Stop.
* A `--remote-debugging-port/pipe` launch shows either nothing (no signal to
  the human) or, with `--enable-automation`, "Chrome is being controlled by
  automated test software" with no Cancel; it also cannot create tab groups
  (there is no CDP tab-group domain).
* The extension keeps the human's own profile, cookies and windows, and puts
  every agent tab in an orange **"Haider"** tab group
  (`chrome.tabs.group` + `chrome.tabGroups.update({title:"Haider",
  color:"orange"})`).

**Ownership.** This lane ships only the extension's presence half
(`browser/haider-presence-extension/`: tab group, `chrome.debugger` attach,
infobar Cancel → `stop`, `nativeMessaging` permission, and a red "!" badge
plus tooltip on the extension's toolbar icon when the native host cannot be
reached — visible only once the user pins the extension; otherwise Chrome
shows just the puzzle-piece menu, and the error is recorded in the extension's
diagnostic trail). It was exercised
in a throwaway Chrome 153 profile through the extension's own self-test; **no
Haider-driven browser run exists yet**. The native messaging host, the
daemon-side browser renderer and the dispatcher hook below are
**webextract-2 deliverables** and do not exist in this tree. webextract-2
must:

1. **Install/load** the extension (enterprise policy, Chrome Web Store, or for
   development `Extensions.loadUnpacked` over `--remote-debugging-pipe
   --enable-unsafe-extension-debugging`; branded Chrome ≥137 ignores
   `--load-extension`).
2. **Connect** a Native Messaging host named `ai.diffforge.haider.browser`
   (host manifest → a `haiderd` subcommand webextract-2 adds). Messages:
   * daemon → extension: `{op:"open", url}` (agent tab in the Haider group +
     debugger attach), `{op:"cdp", id, tabId, method, params}` (forwarded to
     `chrome.debugger.sendCommand`), `{op:"release"}` (detach every agent tab).
   * extension → daemon: `{event:"attached", tabId}`,
     `{event:"cdp_result", id, result|error}`,
     `{event:"presence", surface:"browser", state:"shown"|"hidden"}`,
     `{event:"stop", surface:"browser", tabId, reason:"canceled_by_user"}`.
3. **Register the renderer**:
   `cu_presence::global().register_renderer(PresenceSurface::Browser, factory)`
   where the factory returns a `PresenceRenderer` over the native-messaging
   port. `send(Hide{..})` must issue `{op:"release"}`; `send(Show|Pointer)` may
   be no-ops (Chrome's bar is the indicator). Feed `{event:"stop"}` into the
   `EventSink` as `PresenceEvent::Stop`.
4. **Hook the dispatcher**: call `PresenceLease::begin(Browser, mark, None, in_flight_cancel)`
   (add a `begin_browser` twin of `begin_computer`) around every browser
   action, honour `PresenceRefusal::Stopped` by journaling `Cancelled`, and
   rely on the existing `close_effects` → `PresenceLease::end`.
5. **Android WebView renderer**: an in-app WebView has no Chrome chrome; show
   the same Android chip ("Haider is controlling this browser") via
   `CuPresence` with the Browser label and keep the WebView inside the app's
   own window (so MediaProjection exclusion is unnecessary — the model reads
   DOM, not pixels).

A CDP-only fallback (headless or a browser without extension support) must
still render presence through the desktop overlay (`Screen` surface), never
silently.

## 6. TUI

While the current run has used `computer`/`mobile` within the idle window the
session header's top-right shows `[ ◉ controlling screen · esc stop ]` (or
`phone`), left of the voice chip. It clears at run end and 30 s after the
committed action event, including
when delivery is delayed or history is replayed. Older events cannot replace
a newer surface. Esc cancels the parent session's turn; from a subagent
transcript it first
returns to the parent without cancelling. Use the fleet's confirmed Destroy
action or `haider agent cancel <parent-session> <agent>` to cancel one child,
or the desktop badge Stop for the whole surface. A headless run can be stopped
with `haider run --stop <run-id>`. The pre-existing transient "◉ controlling
your screen — esc to stop" banner (in-flight control actions only) is
unchanged.

## 7. Known limits

* Windows overlay is compile/Clippy-checked by cross-compilation only; it has
  not run on Windows here.
* Linux has no pointer overlay (see §3); the notification Stop button needs a
  server with `actions`; concealing the popup around captures is best effort;
  none of it has run on a real Linux desktop.
* Browser: presence half only; no native host / browser renderer / dispatcher
  hook (webextract-2), so no Haider-driven browser run. The host-error badge
  needs the extension pinned to be seen.
* The live Stop clicks were synthesised by a separate untagged test process,
  not a physical mouse.
* Multi-display: the desktop backends capture the main display; the badge is
  placed on the main screen.
* Android: controller behaviour is proven by JVM tests and the overlay code
  compiles into the APK, but it was not exercised on an emulator. The
  standalone APK has no `mobile.sock` capability client yet (only the legacy
  Termux transport reaches `AndroidCapabilityHandler`), so a daemon-driven
  on-device run is not possible in this tree.
* The macOS "human view" screenshots were taken with the evidence-only
  capturable switch; in production the overlay is invisible to all capture.
## Native macOS verification gate

Run this local gate from a logged-in macOS desktop session with a window
server. It uses real AppKit panels on the executable's main thread and
requires a display refresh after the window list reports all panels absent:

```sh
HAIDER_HARNESS_ROOT="$(cd ../.. && pwd)" # from a harness worktree
CARGO_TARGET_DIR="$PWD/target-presence-gate" \
  "$HAIDER_HARNESS_ROOT/runtime/build-slot.sh" cu-presence-native -- \
  cargo test -p haider-tools --features native-macos-presence-gate \
  --test overlay_macos_native_gate
```

The executable prints `NATIVE_GATE: PASS` when visible panels are refused
and an actual `orderOut` is acknowledged. It prints `NATIVE_GATE: SKIP` with
a reason and exits 77 when no window-server session or primary screen exists;
a skip is not a passing local gate. The gate exercises the real Conceal
command handler as well as its verification routine. Run it 20 times under
the lane's concurrent test load before accepting a macOS presence change. A
hosted macOS runner can run this feature-gated executable when its
logged-in session has a primary screen and window server; a headless runner
exits 77. The current CI workflows do not invoke this optional gate.
