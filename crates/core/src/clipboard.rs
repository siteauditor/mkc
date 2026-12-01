//! Clipboard formats between the OSes. The wire carries HTML and PNG (see
//! `mkc_proto::message::format`); Windows keeps HTML behind a header of byte offsets and images
//! as device-independent bitmaps, and Linux apps may write HTML as UTF-16. These conversions are
//! plain functions, so every OS tests them.

/// Text as Linux apps write it: UTF-8, or UTF-16 behind a byte-order mark, as Firefox writes
/// HTML. A UTF-8 byte-order mark and trailing NULs are dropped.
pub fn decode_text(bytes: &[u8]) -> String {
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    text.trim_end_matches('\0').to_owned()
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
    String::from_utf16_lossy(&units)
}

/// Windows' "HTML Format": a header of byte offsets to the document and to the fragment within
/// it, then the document, in UTF-8.
pub mod html {
    const START: &str = "<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->";

    /// The header, with each offset as ten digits, so its length is known before the offsets.
    fn header(start_html: usize, end_html: usize, start: usize, end: usize) -> String {
        format!(
            "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\n\
             StartFragment:{start:010}\r\nEndFragment:{end:010}\r\n"
        )
    }

    /// `html`, a document with fragment markers or a bare fragment, as "HTML Format", ending
    /// with a NUL.
    pub fn to_windows(html: &str) -> Vec<u8> {
        let marked = html
            .find(START)
            .and_then(|start| {
                let from = start + START.len();
                html[from..].find(END).map(|end| (from, from + end))
            })
            .map(|(start, end)| (html.to_owned(), start, end));
        let (document, start, end) = marked.unwrap_or_else(|| {
            let document = format!("<html><body>\r\n{START}{html}{END}\r\n</body></html>");
            let start = "<html><body>\r\n".len() + START.len();
            (document, start, start + html.len())
        });
        let offset = header(0, 0, 0, 0).len();
        let mut bytes = header(
            offset,
            offset + document.len(),
            offset + start,
            offset + end,
        )
        .into_bytes();
        bytes.extend_from_slice(document.as_bytes());
        bytes.push(0);
        bytes
    }

    /// The HTML in an "HTML Format" block: the document when the header gives one, else the
    /// fragment.
    pub fn from_windows(bytes: &[u8]) -> Option<String> {
        // Each field as the header gave it: missing, or present with an offset or with -1.
        let [mut start_html, mut end_html, mut start, mut end]: [Option<Option<usize>>; 4] =
            [None; 4];
        let mut at = 0;
        // The header is ASCII lines of `Name:value`. The document starts where StartHTML says,
        // or at the first line that is not a field: lines in it that look like fields are text.
        for line in bytes.split(|&byte| byte == b'\n').take(16) {
            if start_html.flatten().is_some_and(|document| at >= document) {
                break;
            }
            at += line.len() + 1;
            let Ok(line) = std::str::from_utf8(line) else {
                break;
            };
            let Some((name, value)) = line.trim_end_matches('\r').split_once(':') else {
                break;
            };
            let offset = value.trim().parse::<i64>().ok();
            let offset = offset.and_then(|offset| usize::try_from(offset).ok());
            let field = match name {
                "StartHTML" => &mut start_html,
                "EndHTML" => &mut end_html,
                "StartFragment" => &mut start,
                "EndFragment" => &mut end,
                "Version" | "SourceURL" | "StartSelection" | "EndSelection" => continue,
                _ => break,
            };
            // A field given twice keeps its first value.
            field.get_or_insert(offset);
        }
        let slice = |start: Option<Option<usize>>, end: Option<Option<usize>>| {
            let (start, end) = (start.flatten()?, end.flatten()?.min(bytes.len()));
            (start <= end).then(|| &bytes[start..end])
        };
        let html = slice(start_html, end_html).or_else(|| slice(start, end))?;
        Some(
            String::from_utf8_lossy(html)
                .trim_end_matches('\0')
                .to_owned(),
        )
    }
}

/// Images: Windows' device-independent bitmaps (`CF_DIB`, `CF_DIBV5`) and PNG.
/// Copied files as Linux desktops list them: `text/uri-list`, one `file://` URI a line, and
/// GNOME's `x-special/gnome-copied-files`, the same after a line saying `copy` or `cut`. mkc's
/// desktop backends hand copied files around as their paths, one a line.
pub mod uris {
    /// The standard list of URIs.
    pub const URI_LIST: &str = "text/uri-list";
    /// GNOME's copied files, which its file manager pastes as copies or moves.
    pub const GNOME: &str = "x-special/gnome-copied-files";
    /// The types copied files are read from, best first, and offered as.
    pub const TYPES: [&str; 2] = [URI_LIST, GNOME];

    /// The local paths in `list`, of either type, one a line, as backends hand them on.
    pub fn paths_text(list: &[u8]) -> Vec<u8> {
        paths(list).join("\n").into_bytes()
    }

    /// Paths, one a line, as `mime_type` holds them.
    pub fn from_paths_text(mime_type: &str, text: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(text);
        let paths: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        if mime_type == GNOME {
            gnome(&paths)
        } else {
            list(&paths)
        }
    }

    /// The paths of the local files in a URI list, or in GNOME's form of one.
    pub fn paths(list: &[u8]) -> Vec<String> {
        String::from_utf8_lossy(list)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| {
                let rest = line.strip_prefix("file://")?;
                // The host, if any, before the path: only this machine's own.
                let path = match rest.find('/') {
                    Some(0) => rest,
                    Some(at) if matches!(&rest[..at], "localhost") => &rest[at..],
                    _ => return None,
                };
                decode(path)
            })
            // A path with a line break, or another control character, cannot be listed one a
            // line; no file worth copying is named so.
            .filter(|path| !path.chars().any(char::is_control))
            .collect()
    }

    /// `paths` as a URI list.
    pub fn list(paths: &[&str]) -> Vec<u8> {
        paths
            .iter()
            .map(|path| format!("file://{}\r\n", encode(path)))
            .collect::<String>()
            .into_bytes()
    }

    /// `paths` as GNOME's copied files, to paste as copies.
    pub fn gnome(paths: &[&str]) -> Vec<u8> {
        let uris: Vec<String> = paths
            .iter()
            .map(|path| format!("file://{}", encode(path)))
            .collect();
        format!("copy\n{}", uris.join("\n")).into_bytes()
    }

    fn encode(path: &str) -> String {
        let mut encoded = String::new();
        for byte in path.bytes() {
            if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
                encoded.push(char::from(byte));
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    fn decode(text: &str) -> Option<String> {
        let mut bytes = Vec::with_capacity(text.len());
        let mut chars = text.bytes();
        while let Some(byte) = chars.next() {
            if byte == b'%' {
                let high = char::from(chars.next()?).to_digit(16)?;
                let low = char::from(chars.next()?).to_digit(16)?;
                bytes.push(u8::try_from(high * 16 + low).ok()?);
            } else {
                bytes.push(byte);
            }
        }
        String::from_utf8(bytes).ok()
    }
}

/// Copied files as Windows holds them, `CF_HDROP`: a `DROPFILES` header, then the paths, each
/// ending in a NUL, and one more NUL after the last.
pub mod hdrop {
    use anyhow::{Result, ensure};

    /// The header's size: the paths' offset, a point, and two flags.
    const HEADER: usize = 20;

    /// The paths in a `CF_HDROP` block, one a line.
    pub fn paths_text(block: &[u8]) -> Result<Vec<u8>> {
        ensure!(block.len() >= HEADER, "the copied files' list is cut short");
        let word = |at: usize| {
            u32::from_le_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]])
        };
        let start = usize::try_from(word(0)).unwrap_or(usize::MAX);
        let wide = word(16) != 0;
        ensure!(
            (HEADER..=block.len()).contains(&start),
            "the copied files' list points outside itself"
        );
        let body = &block[start..];
        let paths: Vec<String> = if wide {
            let units: Vec<u16> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            units
                .split(|unit| *unit == 0)
                .take_while(|path| !path.is_empty())
                .map(String::from_utf16_lossy)
                .collect()
        } else {
            // The system's code page: only ASCII is read for certain.
            body.split(|byte| *byte == 0)
                .take_while(|path| !path.is_empty())
                .map(|path| path.iter().map(|&byte| char::from(byte)).collect())
                .collect()
        };
        // Windows refuses control characters in names; a list holding them is not of files.
        let paths: Vec<String> = paths
            .into_iter()
            .filter(|path| !path.chars().any(char::is_control))
            .collect();
        ensure!(!paths.is_empty(), "the copied files' list is empty");
        Ok(paths.join("\n").into_bytes())
    }

    /// Paths, one a line, as a `CF_HDROP` block of UTF-16 paths.
    pub fn from_paths_text(text: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(text);
        let mut block = Vec::new();
        block.extend_from_slice(&u32::try_from(HEADER).unwrap_or(20).to_le_bytes());
        // The drop point and whether it is outside a window's client area: unused.
        block.extend_from_slice(&[0; 12]);
        block.extend_from_slice(&1u32.to_le_bytes());
        for path in text.lines().filter(|line| !line.is_empty()) {
            for unit in path.encode_utf16().chain([0]) {
                block.extend_from_slice(&unit.to_le_bytes());
            }
        }
        block.extend_from_slice(&[0, 0]);
        block
    }
}

pub mod image {
    use std::io::Cursor;

    use anyhow::{Context, Result, bail, ensure};

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    /// `BITMAPINFOHEADER`, the smallest header mkc reads and the one it writes.
    const INFO_HEADER: usize = 40;

    fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
        let field = bytes
            .get(at..at + 2)
            .context("the bitmap header is cut short")?;
        Ok(u16::from_le_bytes([field[0], field[1]]))
    }

    fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
        let field = bytes
            .get(at..at + 4)
            .context("the bitmap header is cut short")?;
        Ok(u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
    }

    /// One channel picked out of a pixel by its mask, scaled to 8 bits.
    #[derive(Clone, Copy)]
    struct Channel {
        mask: u32,
        shift: u32,
        max: u32,
    }

    impl Channel {
        fn new(mask: u32) -> Self {
            let shift = if mask == 0 { 0 } else { mask.trailing_zeros() };
            Self {
                mask,
                shift,
                max: mask.checked_shr(shift).unwrap_or(0),
            }
        }

        fn get(self, pixel: u32) -> u8 {
            if self.max == 0 {
                return 0;
            }
            let value = u64::from((pixel & self.mask) >> self.shift);
            // At most 255, since value is at most max; in 64 bits, as a mask may be 32 bits wide.
            u8::try_from(value * 255 / u64::from(self.max)).unwrap_or(u8::MAX)
        }
    }

    /// Encodes a device-independent bitmap, as `CF_DIB` or `CF_DIBV5` holds it, as a PNG.
    /// 24- and 32-bit bitmaps are read; others are refused.
    pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
        let header = u32_at(dib, 0)? as usize;
        ensure!(
            header >= INFO_HEADER && header <= dib.len(),
            "a {header}-byte bitmap header is not one mkc reads"
        );
        let width = i32::from_le_bytes(u32_at(dib, 4)?.to_le_bytes());
        let height = i32::from_le_bytes(u32_at(dib, 8)?.to_le_bytes());
        let bits = u16_at(dib, 14)?;
        let compression = u32_at(dib, 16)?;
        ensure!(width > 0 && height != 0, "the bitmap has no pixels");
        let (width, rows) = (
            width.unsigned_abs() as usize,
            height.unsigned_abs() as usize,
        );
        let bottom_up = height > 0;

        // 32-bit pixels name their channels by masks, inside a larger header or after a small one.
        let (channels, masks_after) = match (bits, compression) {
            (24, BI_RGB) => (None, 0),
            (32, BI_RGB) => (
                Some([0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000].map(Channel::new)),
                0,
            ),
            (32, BI_BITFIELDS) => {
                let (masks, after) = if header >= 52 {
                    (dib.get(40..52), 0)
                } else {
                    (dib.get(header..header + 12), 12)
                };
                let masks = masks.context("the bitmap's colour masks are missing")?;
                let alpha = if header >= 56 { u32_at(dib, 52)? } else { 0 };
                (
                    Some([
                        Channel::new(u32_at(masks, 0)?),
                        Channel::new(u32_at(masks, 4)?),
                        Channel::new(u32_at(masks, 8)?),
                        Channel::new(alpha),
                    ]),
                    after,
                )
            }
            _ => bail!("a {bits}-bit bitmap (compression {compression}) is not one mkc reads"),
        };
        let stride = (width * usize::from(bits)).div_ceil(32) * 4;
        let start = header + masks_after;
        let size = stride
            .checked_mul(rows)
            .context("the bitmap is too large")?;
        let pixels = dib
            .get(start..start.checked_add(size).context("the bitmap is too large")?)
            .context("the bitmap's pixels are cut short")?;

        let mut rgba = Vec::with_capacity(width * rows * 4);
        for row in 0..rows {
            let source = if bottom_up { rows - 1 - row } else { row };
            let line = &pixels[source * stride..source * stride + stride];
            match channels {
                None => {
                    let (triples, _) = line.as_chunks::<3>();
                    for &[blue, green, red] in &triples[..width] {
                        rgba.extend_from_slice(&[red, green, blue, 255]);
                    }
                }
                Some([red, green, blue, alpha]) => {
                    let (quads, _) = line.as_chunks::<4>();
                    for quad in &quads[..width] {
                        let pixel = u32::from_le_bytes(*quad);
                        rgba.extend_from_slice(&[
                            red.get(pixel),
                            green.get(pixel),
                            blue.get(pixel),
                            alpha.get(pixel),
                        ]);
                    }
                }
            }
        }
        // Most 32-bit bitmaps leave the fourth byte unused, as zero: they are opaque.
        if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        encode_png(&rgba, width, rows)
    }

    fn encode_png(rgba: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(
            &mut png,
            u32::try_from(width).context("the image is too wide")?,
            u32::try_from(height).context("the image is too tall")?,
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().context("encoding the PNG")?;
        writer.write_image_data(rgba).context("encoding the PNG")?;
        writer.finish().context("encoding the PNG")?;
        Ok(png)
    }

    /// Decodes a PNG into RGBA, 8 bits a channel, using at most `limit` bytes: (width, height,
    /// pixels).
    pub fn decode_png(png: &[u8], limit: usize) -> Result<(usize, usize, Vec<u8>)> {
        let mut decoder =
            png::Decoder::new_with_limits(Cursor::new(png), png::Limits { bytes: limit });
        decoder.set_transformations(
            png::Transformations::EXPAND
                | png::Transformations::STRIP_16
                | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info().context("reading the PNG")?;
        let size = reader
            .output_buffer_size()
            .context("the PNG is too large")?;
        ensure!(size <= limit, "the PNG is too large to decode");
        let mut buffer = vec![0; size];
        let info = reader.next_frame(&mut buffer).context("decoding the PNG")?;
        buffer.truncate(info.buffer_size());
        let (width, height) = (info.width as usize, info.height as usize);
        let rgba = match info.color_type {
            png::ColorType::Rgba => buffer,
            png::ColorType::GrayscaleAlpha => buffer
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
                .collect(),
            other => bail!("the PNG decoded as {other:?}, not RGBA"),
        };
        Ok((width, height, rgba))
    }

    /// A PNG as a 32-bit device-independent bitmap for `CF_DIB`, using at most `limit` bytes
    /// for the decoded pixels. Apps that read `CF_DIB` mostly ignore alpha, so transparent
    /// pixels are laid over white.
    pub fn png_to_dib(png: &[u8], limit: usize) -> Result<Vec<u8>> {
        let (width, height, rgba) = decode_png(png, limit)?;
        let size = u32::try_from(rgba.len()).context("the image is too large")?;
        let mut dib = Vec::with_capacity(INFO_HEADER + rgba.len());
        let width_field = i32::try_from(width).context("the image is too wide")?;
        let height_field = i32::try_from(height).context("the image is too tall")?;
        for field in [
            u32::try_from(INFO_HEADER).unwrap_or(40).to_le_bytes(),
            width_field.to_le_bytes(),
            // Positive: rows run bottom-up, as most readers expect.
            height_field.to_le_bytes(),
        ] {
            dib.extend_from_slice(&field);
        }
        dib.extend_from_slice(&1u16.to_le_bytes()); // planes
        dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        dib.extend_from_slice(&BI_RGB.to_le_bytes());
        dib.extend_from_slice(&size.to_le_bytes());
        // 96 dots per inch, then no palette.
        for field in [3780u32, 3780, 0, 0] {
            dib.extend_from_slice(&field.to_le_bytes());
        }
        let over_white = |channel: u8, alpha: u8| {
            let (channel, alpha) = (u32::from(channel), u32::from(alpha));
            let mixed = (channel * alpha + 255 * (255 - alpha) + 127) / 255;
            u8::try_from(mixed).unwrap_or(u8::MAX)
        };
        for row in rgba.chunks_exact(width * 4).rev() {
            for &[red, green, blue, alpha] in row.as_chunks::<4>().0 {
                dib.extend_from_slice(&[
                    over_white(blue, alpha),
                    over_white(green, alpha),
                    over_white(red, alpha),
                    255,
                ]);
            }
        }
        Ok(dib)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_file_lists_carry_paths_both_ways() {
        use super::hdrop;
        let text = "C:\\Users\\u\\Report ✓.pdf\nD:\\photos";
        let block = hdrop::from_paths_text(text.as_bytes());
        assert_eq!(&block[..4], &20u32.to_le_bytes());
        assert_eq!(hdrop::paths_text(&block).unwrap(), text.as_bytes());
        // An ANSI list, as old apps make.
        let mut ansi = vec![20, 0, 0, 0];
        ansi.extend_from_slice(&[0; 16]);
        ansi.extend_from_slice(b"C:\\a.txt\0C:\\b.txt\0\0");
        assert_eq!(hdrop::paths_text(&ansi).unwrap(), b"C:\\a.txt\nC:\\b.txt");
        // Cut short, pointing past its end, or empty: refused.
        assert!(hdrop::paths_text(&block[..10]).is_err());
        let mut outside = block.clone();
        outside[..4].copy_from_slice(&999u32.to_le_bytes());
        assert!(hdrop::paths_text(&outside).is_err());
        assert!(hdrop::paths_text(&hdrop::from_paths_text(b"")).is_err());
    }

    #[test]
    fn uri_lists_carry_paths_both_ways() {
        use super::uris;
        let paths = ["/home/u/My Report.pdf", "/tmp/ünï/a%b.txt"];
        let list = uris::list(&paths);
        assert_eq!(
            String::from_utf8_lossy(&list),
            "file:///home/u/My%20Report.pdf\r\nfile:///tmp/%C3%BCn%C3%AF/a%25b.txt\r\n"
        );
        assert_eq!(uris::paths(&list), paths);
        assert_eq!(uris::paths(&uris::gnome(&paths)), paths);
        let text = paths.join("\n");
        for mime_type in uris::TYPES {
            let held = uris::from_paths_text(mime_type, text.as_bytes());
            assert_eq!(uris::paths_text(&held), text.as_bytes(), "{mime_type}");
        }
        // Comments, other schemes and other hosts are skipped.
        let mixed = b"# a comment\r\nhttps://example.com/x\r\nfile://elsewhere/x\r\nfile://localhost/etc/hosts\r\n";
        assert_eq!(uris::paths(mixed), ["/etc/hosts"]);
        // A line break hidden in a path would split it in two: the path is left out.
        assert_eq!(
            uris::paths(b"file:///tmp/a%0Ab\r\nfile:///tmp/c"),
            ["/tmp/c"]
        );
    }

    use super::image::{decode_png, dib_to_png, png_to_dib};
    use super::{decode_text, html};

    #[test]
    fn text_from_linux_apps_decodes_from_any_unicode_form() {
        assert_eq!(decode_text(b"plain\0"), "plain");
        assert_eq!(decode_text(b"\xEF\xBB\xBFbom"), "bom");
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("<b>é</b>".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_text(&utf16), "<b>é</b>");
    }

    #[test]
    fn html_survives_the_trip_through_windows() {
        let fragment = "<b>bold</b> and <i>ünïcode</i>";
        let block = html::to_windows(fragment);
        assert_eq!(block.last(), Some(&0));
        let text = std::str::from_utf8(&block[..block.len() - 1]).unwrap();
        let offset = |name: &str| -> usize {
            let at = text.find(name).unwrap() + name.len() + 1;
            text[at..at + 10].parse().unwrap()
        };
        assert_eq!(
            &text[offset("StartFragment")..offset("EndFragment")],
            fragment
        );
        assert!(text[offset("StartHTML")..offset("EndHTML")].starts_with("<html>"));
        let back = html::from_windows(&block).unwrap();
        assert!(back.contains(fragment) && back.ends_with("</html>"));
        // A document that marks its fragment keeps its own markup.
        let document = "<html><head><style>b{}</style></head><body><!--StartFragment--><b>x</b><!--EndFragment--></body></html>";
        assert_eq!(
            html::from_windows(&html::to_windows(document)).unwrap(),
            document
        );
    }

    #[test]
    fn html_from_windows_apps_reads_by_its_offsets() {
        // As some apps write it: no document offsets, only the fragment's.
        let body = "<html><body><!--StartFragment-->hi<!--EndFragment--></body></html>";
        let head = "Version:1.0\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
        let start = head.len() + body.find("hi").unwrap();
        let head = head
            .replacen("0000000000", &format!("{start:010}"), 1)
            .replacen("0000000000", &format!("{:010}", start + 2), 1);
        let block = format!("{head}{body}");
        assert_eq!(html::from_windows(block.as_bytes()).unwrap(), "hi");
        assert_eq!(html::from_windows(b"<html>no header</html>"), None);
        // A copied block, copied again: its old header is text in the new document.
        let copied = html::to_windows("<b>x</b>");
        let text = std::str::from_utf8(&copied[..copied.len() - 1]).unwrap();
        assert_eq!(
            html::from_windows(&html::to_windows(text)).as_deref(),
            Some(text)
        );
        assert_eq!(
            html::from_windows(b"Version:0.9\r\nStartHTML:9999\r\nEndHTML:10000\r\n"),
            None
        );
    }

    /// A bitmap header for `width` by `height` pixels, bottom-up when `height` is positive.
    fn info(width: i32, height: i32, bits: u16, compression: u32) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&width.to_le_bytes());
        dib.extend_from_slice(&height.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&bits.to_le_bytes());
        dib.extend_from_slice(&compression.to_le_bytes());
        dib.extend_from_slice(&[0; 20]);
        dib
    }

    #[test]
    fn a_24_bit_bitmap_becomes_a_png_with_its_rows_in_order() {
        // Two by two, bottom-up, each row padded to 8 bytes.
        let mut dib = info(2, 2, 24, 0);
        // Bottom row: blue, white. Top row: red, green. Pixels are stored B, G, R.
        dib.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        let png = dib_to_png(&dib).unwrap();
        let (width, height, rgba) = decode_png(&png, 1 << 20).unwrap();
        assert_eq!((width, height), (2, 2));
        assert_eq!(
            rgba,
            [
                255, 0, 0, 255, 0, 255, 0, 255, // red, green
                0, 0, 255, 255, 255, 255, 255, 255, // blue, white
            ]
        );
    }

    #[test]
    fn a_32_bit_bitmap_keeps_its_alpha_only_when_it_has_one() {
        // Top-down, one row: an unused fourth byte means opaque.
        let mut dib = info(2, -1, 32, 0);
        dib.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        let (_, _, rgba) = decode_png(&dib_to_png(&dib).unwrap(), 1 << 20).unwrap();
        assert_eq!(rgba, [3, 2, 1, 255, 6, 5, 4, 255]);
        // Masks after a small header, with a set alpha byte.
        let mut dib = info(1, 1, 32, 3);
        for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF] {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.extend_from_slice(&[30, 20, 10, 128]);
        let (_, _, rgba) = decode_png(&dib_to_png(&dib).unwrap(), 1 << 20).unwrap();
        assert_eq!(rgba, [10, 20, 30, 255]);
        // A BITMAPV5HEADER with an alpha mask, as browsers write CF_DIBV5.
        let mut dib = info(1, 1, 32, 3);
        dib[..4].copy_from_slice(&124u32.to_le_bytes());
        for mask in [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000] {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.resize(124, 0);
        dib.extend_from_slice(&[30, 20, 10, 128]);
        let (_, _, rgba) = decode_png(&dib_to_png(&dib).unwrap(), 1 << 20).unwrap();
        assert_eq!(rgba, [10, 20, 30, 128]);
        // A mask may span all 32 bits; scaling it must not overflow.
        let mut dib = info(1, 1, 32, 3);
        for mask in [u32::MAX, 0x0000_FF00, 0x0000_00FF] {
            dib.extend_from_slice(&mask.to_le_bytes());
        }
        dib.extend_from_slice(&[0xFF; 4]);
        let (_, _, rgba) = decode_png(&dib_to_png(&dib).unwrap(), 1 << 20).unwrap();
        assert_eq!(rgba, [255, 255, 255, 255]);
    }

    #[test]
    fn a_png_becomes_a_bitmap_and_back() {
        let mut dib = info(3, 2, 24, 0);
        // Rows of 9 bytes padded to 12.
        dib.extend_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 0, 0, 0]);
        dib.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0]);
        let png = dib_to_png(&dib).unwrap();
        let back = png_to_dib(&png, 1 << 20).unwrap();
        assert_eq!(back.len(), 40 + 3 * 2 * 4);
        assert_eq!(dib_to_png(&back).unwrap(), png);
    }

    #[test]
    fn broken_or_huge_images_are_refused() {
        assert!(dib_to_png(&[1, 2, 3]).is_err());
        let mut dib = info(1000, 1000, 24, 0);
        dib.extend_from_slice(&[0; 16]);
        assert!(dib_to_png(&dib).is_err());
        assert!(dib_to_png(&info(1, 1, 8, 0)).is_err());
        let png = dib_to_png(&{
            let mut dib = info(64, 64, 32, 0);
            dib.extend_from_slice(&[0; 64 * 64 * 4]);
            dib
        })
        .unwrap();
        assert!(png_to_dib(&png, 1000).is_err());
        assert!(decode_png(b"not a png", 1 << 20).is_err());
    }
}
