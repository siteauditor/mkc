# Phase 2: the Windows backend on Windows 11

Tested on 2026-11-30 on a physical PC running Windows 11 build 26300 (x86_64) with the US keyboard
layout (`0x04090409`) and one 1920×1080 monitor at 96 DPI (100%). mkc ran as a standard user at
Medium integrity, without UIAccess, on the `Default` input desktop. CI runs the Windows desktop
tests on GitHub's `windows-2025` (x86_64) and `windows-11-arm` (ARM64) runners.

## Results

| Goal | Result |
|---|---|
| Local capture-to-injection loop | **Met.** `mkc spike mirror` sent 30 s of normal use through the low-level hooks and back out through `SendInput`: 25 key presses, 9 clicks, 34 scroll steps and 474 pointer moves, every one injected back. Typing, clicking, dragging and scrolling felt normal, and a held key repeated at the usual rate. The hook watchdog never had to reinstall the hooks. |
| Text clipboard read and write without echo loops | **Met.** mkc recognised its own write as its own, so it would not send it back, and read text copied in Notepad exactly. |
| Injection | **Works.** The pointer traced its square, and two injected Mute taps showed the volume overlay twice. |
| Edge crossing, cursor parking and hiding | **Works.** A push into the right edge at (1919, 610) hid and parked the cursor. Moving back across the edge brought it back at (1918, 611), beside where it left the simulated machine. |
| AltGr fix | **Not tested live.** The US layout has no AltGr. Unit tests cover recognising the fake left Ctrl that Windows sends ahead of AltGr. |
| Desktop tests in CI | **Pass** on both runners: the hooks swallow and report input while remote, mkc's own input passes them, injected motion lands on the exact pixel, and the clipboard tells mkc's writes from another process's. |

## Findings

### One copy can raise several clipboard notifications

A single Ctrl+C in Notepad produced three clipboard change notifications, each with the same text.
mkc's own write produced one, so the listener is not registered twice. The cause is not known yet:
Notepad may write the clipboard several times. Logging each change's sequence number and owner
process would tell.

Either way, phase 3 must collapse repeats of the same text before sending. It must still send a
deliberate re-copy made after the other machine's clipboard changed.

### A clipboard test's other app must be another process

The CI clipboard test failed in two runs while its "other app" wrote from inside the test process.
Once mkc reported the reason, it showed that mkc had opened the clipboard but `GlobalLock` failed on
the text. The first fix assumed Windows' clipboard history held the clipboard, which was wrong.

The likely cause: within one process, Windows can hand the reader the very memory block the writer
gave the clipboard, and that block becomes invalid once the writer's window is gone. Writing
through `clip.exe`, a separate process like every real app, fixed it on both runners.

## Implementation notes

- Every event mkc injects carries `dwExtraInfo` = `0x006D6B63` ("mkc"), so mkc's own hooks let its
  input through. Input other programs inject is treated as the user's, which is how the CI tests
  stand in for a person.
- Windows never auto-repeats injected keys. When capturing, mkc swallows physical auto-repeat. When
  injecting, it repeats the last held key itself, at the user's keyboard delay and speed.
- Keys travel by scan code, with `KEYEVENTF_EXTENDEDKEY` for keys whose code has the `E0` prefix.
  Pause goes by virtual key, because its `E1` sequence has no scan-code form. NumLock and Pause
  share make code `0x45`, and their virtual keys tell them apart.
- Absolute motion uses `MOUSEEVENTF_VIRTUALDESK` and rounds coordinates up when normalizing, so
  each move lands on the intended pixel. Fractional motion carries over to the next event.
- `OpenClipboard` fails while another program holds the clipboard. Clipboard managers, Windows'
  clipboard history and remote desktop clients all react to the same notification. So mkc retries
  for up to a second, and reports a change it cannot read, with the reason, instead of dropping it.
- At Medium integrity, mkc's input cannot reach elevated windows or UAC prompts. That needs the
  phase 4 service.

## Reproducing

```powershell
mkc probe
mkc spike inject                         # pointer square and two Mute taps
mkc spike mirror --seconds 30            # use the PC normally; Ctrl+Alt+Del always works
mkc spike edge --edge right              # push into the edge; move back or press Escape
mkc spike clipboard watch --seconds 30   # copy text in other apps
mkc spike clipboard write "some text"; mkc spike clipboard read
cargo test -p mkc-platform-windows --test desktop   # moves the pointer and types for a moment
```

## Open items

- AltGr on a layout that has it, such as German, French or Polish.
- Two or more monitors, and mixed DPI, on real hardware. Unit tests cover the outer edges of
  monitors of different sizes.
- ARM64 Windows on real hardware; so far only CI has run it.
- Why one copy raised three clipboard notifications.
- Elevated windows, UAC prompts and the secure desktop, through the phase 4 service.
