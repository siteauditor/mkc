# Phase 4, milestone 4: a richer clipboard

The clipboard now carries formatted text and images as well as text, between any two of Windows
and Linux. A copy no longer travels when it is made: the other machines learn only which
formats it comes in, and the data moves when an app there pastes it, in the one format that app
asks for. Copying a large screenshot costs nothing until it is pasted somewhere else.

Each machine can turn sharing off and cap the size of a copy, in the settings window's
**Clipboard** tab or with `mkc clipboard`.

## Using it

- Copy on one machine, and paste on another, as before. Text, formatted text (HTML, as browsers
  and office apps copy it) and images (PNG) all paste.
- `mkc clipboard` shows the settings. `mkc clipboard off` keeps this machine's clipboard to
  itself, and `mkc clipboard on` shares it again.
- `mkc clipboard --max-mb 8` sets the largest copy this machine sends or fetches. The default is
  32 MB and the limit is 64 MB.
- `mkc status` has a line for the clipboard.
- The settings apply at once, without restarting mkc.

Copies an app marks as secret stay on the machine where they were made:
- on Windows, those with `ExcludeClipboardContentFromMonitorProcessing`, or with
  `CanIncludeInClipboardHistory` set to zero;
- on Linux, those with KDE's password-manager hint.

## How it works

### Offer and fetch

These protocol messages are new, behind a `clipboard` capability that replaces `clipboard-text`:

1. **`ClipboardOffer { serial, formats }`**: after a copy, the machine sends each peer the
   formats it can provide, as MIME types: `text/plain;charset=utf-8`, `text/html` and
   `image/png`. A peer ignores formats it doesn't know, so new formats need no new capability.
2. The peer puts the offer on its own clipboard, naming the formats but holding no data.
3. **`ClipboardFetch { request, serial, format, max }`**: when an app there pastes, the peer
   asks for that format. `max` is the smaller of the two machines' size limits.
4. The answer is a **`ClipboardData`** transfer on a stream of its own, so a large image never
   delays a keystroke. A refusal is a **`ClipboardRefused`** with a reason, which goes to the log.
5. A paste waits up to 10 s, then fails. So does a paste whose source machine is not connected.

The serial makes a fetch name the copy it was offered for. If the source machine's clipboard
has changed since, the fetch is refused rather than served with the newer content. That matters
when the newer copy is a password.

On Windows the serial is checked twice:
- The engine refuses a fetch for an older serial.
- The read itself checks the clipboard's sequence number, while the clipboard is open, so a
  copy made between the two checks is refused too.

On Linux the backend counts changes of the selection's owner for the same purpose.

### On each desktop

- **Windows**:
  - **Offers** use delayed rendering. mkc names the formats with `SetClipboardData(format, NULL)`
    and supplies each one on `WM_RENDERFORMAT`, while the pasting app waits.
  - **Format mapping**: text is `CF_UNICODETEXT` and formatted text is "HTML Format", whose
    header of byte offsets mkc writes and reads. An image is offered both as "PNG", which keeps
    transparency, and as `CF_DIB` for apps such as Paint.
  - **Images**: mkc converts PNG to a 32-bit bitmap, laid over white where the image was
    transparent. In the other direction, it reads PNG when the copying app offers it, and
    otherwise `CF_DIB` or `CF_DIBV5`, which it encodes as PNG.
  - **Threads**: reads run on a thread of their own, so a slow app never holds up input. Offers
    are posted to the clipboard thread, so they never wait behind a paste in progress.
  - **When mkc exits** while its offer is on the clipboard, it empties the clipboard rather than
    leave formats nobody can provide.
- **Linux**:
  - **Portal**: mkc goes through the Clipboard portal on the RemoteDesktop session. It offers
    MIME types with `SetSelection` and answers `SelectionTransfer` once the peer's data arrives.
  - **Reading**: it reads with `SelectionRead`.
  - **Encodings**: HTML that Firefox writes as UTF-16 becomes UTF-8.
  - **Non-blocking**: reads and writes run beside the backend's command loop, so a large paste
    never delays input.
- **The conversions** are in `mkc-core::clipboard`, as plain functions, so they're tested on
  every OS: Windows' HTML Format, bitmaps to and from PNG, and Unicode decoding. PNG uses the
  `png` crate, which was already in the build through Slint.

### Loops and echoes

- **mkc's own copies**: each desktop already tells mkc's offers apart from other apps' copies,
  and mkc never offers its own back.
- **Readers that fetch at once**: with Windows' clipboard history on, Windows reads each new
  copy right away, so on that machine a copy from another machine travels as soon as it is
  offered, much as before this milestone.
- **Clipboard managers**: a clipboard manager that copies mkc's offer right away is a new case.
  On two machines, two such managers could pass one copy back and forth forever. A change within
  one second of mkc filling the clipboard is therefore kept local and not offered.

### Compatibility

An mkc from before this milestone announces `clipboard-text`. This one no longer does, so the
two share input but not the clipboard. mkc logs that the other side needs updating.

## Tests

- **Conversions** (`mkc-core`):
  - HTML Format both ways, including documents that mark their own fragment, and apps that give
    only the fragment's offsets;
  - 24- and 32-bit bitmaps to PNG, with masks before or inside the header and with alpha;
  - PNG to bitmap and back;
  - broken or oversized images, which are refused;
  - UTF-16 HTML.
- **The engine**:
  - a copy is offered and read only when the peer pastes it;
  - a later copy or a secret is never sent for an earlier offer;
  - a peer's copy is fetched on paste;
  - a paste fails on refusal, on silence or when the peer is lost;
  - a clipboard manager's echo is not offered back;
  - with sharing off, nothing is offered, taken or read.
- **Two engines over real QUIC**: a 5 MB image offered by one is fetched by the other on paste.
- **Windows, on GitHub's Windows runners**:
  - mkc's offer pastes into another process: text through `Get-Clipboard`, HTML and an image
    through .NET;
  - an image another process copies is read back as PNG;
  - a read for an earlier change is refused.

## Live test

Between Ubuntu 26.04 (GNOME 50) and Windows 11, on 2026-12-01:

- **Windows to Linux**: a screenshot taken with Win+Shift+S was offered at once, and its first
  paste on Linux fetched the 25.5 KB PNG in 143 ms. Each later paste fetched it again, in 1 to
  5 ms.
- **Linux to Windows**: an image copied on Linux was offered at once. Pasted on Windows 3 seconds
  later, it was sent as a 25 KB PNG in 2 ms.
- **Untested live**: plain text and formatted text. CI's Windows tests cover pasting both into
  another process, and text uses the same offer and fetch as images.
