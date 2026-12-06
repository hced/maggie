//! KDE/KWin screen capture backend (`org.kde.KWin.ScreenShot2`).
//!
//! KWin implements `wlr-layer-shell` but not `zwlr_screencopy`, so the frozen
//! frame is fetched over D-Bus instead: KWin writes the raw pixels of an
//! output into a file descriptor passed with the call, and describes them in
//! the reply (`width`, `height`, `stride` and the pixel format, as defined by
//! `QImage::Format`).

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::time::Duration;

use anyhow::{Context, bail};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{Fd, OwnedValue, Value};

use crate::render::RgbaBuffer;

const SERVICE: &str = "org.kde.KWin";
const PATH: &str = "/org/kde/KWin/ScreenShot2";
const INTERFACE: &str = "org.kde.KWin.ScreenShot2";

/// Capture one output as an opaque RGBA frame in native (physical) pixels.
///
/// `output_name` is the compositor's output name (e.g. `eDP-1`). When it is
/// `None`, or KWin does not know that name, the whole workspace is captured.
pub fn capture_frame(output_name: Option<&str>) -> anyhow::Result<RgbaBuffer> {
    let connection = Connection::session().context("cannot connect to the session bus")?;
    let proxy = Proxy::new(&connection, SERVICE, PATH, INTERFACE)
        .context("KWin does not provide org.kde.KWin.ScreenShot2")?;

    let Some(name) = output_name else {
        return capture(&proxy, None);
    };
    match capture(&proxy, Some(name)) {
        Ok(frame) => Ok(frame),
        Err(e) => {
            tracing::warn!("CaptureScreen({name}) failed ({e:#}); capturing the whole workspace");
            capture(&proxy, None)
        }
    }
}

fn capture(proxy: &Proxy<'_>, output_name: Option<&str>) -> anyhow::Result<RgbaBuffer> {
    let (mut reader, writer) =
        std::os::unix::net::UnixStream::pair().context("cannot create the capture pipe")?;
    reader.set_read_timeout(Some(Duration::from_secs(10)))?;

    // Maggie draws the cursor itself, at its magnified position; and the
    // overlay has no buffer attached at capture time, so neither the system
    // cursor nor our own output can end up in the frame.
    let options: HashMap<&str, Value<'_>> = HashMap::from([
        ("include-cursor", Value::from(false)),
        ("hide-caller-windows", Value::from(true)),
        // Physical pixels: a scaled capture would blur the magnified view.
        ("native-resolution", Value::from(true)),
    ]);

    let fd = Fd::from(writer.as_fd());
    let reply: HashMap<String, OwnedValue> = match output_name {
        Some(name) => proxy.call("CaptureScreen", &(name, options, fd))?,
        None => proxy.call("CaptureWorkspace", &(options, fd))?,
    };
    // KWin writes the pixels from a worker thread once the reply is out, so
    // close our end and read the frame until EOF.
    drop(writer);

    let kind = reply
        .get("type")
        .and_then(|value| <&str>::try_from(value).ok())
        .unwrap_or("raw");
    if kind != "raw" {
        bail!("KWin returned an unsupported screenshot type `{kind}`");
    }

    let width = u32_field(&reply, "width")? as usize;
    let height = u32_field(&reply, "height")? as usize;
    let stride = u32_field(&reply, "stride")? as usize;
    let format = u32_field(&reply, "format")?;

    let mut raw = Vec::new();
    reader
        .read_to_end(&mut raw)
        .context("cannot read the captured frame")?;

    let data = to_rgba(&raw, width, height, stride, format)?;
    Ok(RgbaBuffer {
        width: width as i32,
        height: height as i32,
        data,
    })
}

fn u32_field(reply: &HashMap<String, OwnedValue>, key: &str) -> anyhow::Result<u32> {
    let value = reply
        .get(key)
        .with_context(|| format!("KWin screenshot reply has no `{key}`"))?;
    u32::try_from(value).with_context(|| format!("KWin screenshot `{key}` is not a u32"))
}

/// Convert KWin's `QImage` pixel data into tightly packed RGBA.
fn to_rgba(
    raw: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    format: u32,
) -> anyhow::Result<Vec<u8>> {
    let bpp = match format {
        // Format_RGB32 / ARGB32 / ARGB32_Premultiplied: stored as B, G, R, A.
        4..=6 => 4,
        // Format_RGB888 (HDR/wide gamut captures): R, G, B.
        13 => 3,
        // Format_RGBX8888 / RGBA8888 / RGBA8888_Premultiplied: R, G, B, A.
        16..=18 => 4,
        other => bail!("unsupported KWin screenshot pixel format {other}"),
    };
    if width == 0 || height == 0 {
        bail!("KWin returned an empty screenshot ({width}x{height})");
    }
    if stride < width * bpp || raw.len() < stride * height {
        bail!(
            "KWin screenshot data is inconsistent: {width}x{height} stride {stride}, {} bytes",
            raw.len()
        );
    }

    let mut out = vec![0u8; width * height * 4];
    for (y, row) in raw.chunks_exact(stride).take(height).enumerate() {
        for (x, px) in row[..width * bpp].chunks_exact(bpp).enumerate() {
            let o = (y * width + x) * 4;
            let rgba = match format {
                // Format_RGB32: the fourth byte is padding, not alpha.
                4 => [px[2], px[1], px[0], 255],
                5 => [px[2], px[1], px[0], px[3]],
                6 => {
                    let a = px[3];
                    [
                        unpremultiply(px[2], a),
                        unpremultiply(px[1], a),
                        unpremultiply(px[0], a),
                        a,
                    ]
                }
                13 | 16 => [px[0], px[1], px[2], 255],
                17 => [px[0], px[1], px[2], px[3]],
                18 => {
                    let a = px[3];
                    [
                        unpremultiply(px[0], a),
                        unpremultiply(px[1], a),
                        unpremultiply(px[2], a),
                        a,
                    ]
                }
                _ => unreachable!("pixel format checked above"),
            };
            out[o..o + 4].copy_from_slice(&rgba);
        }
    }
    Ok(out)
}

fn unpremultiply(channel: u8, alpha: u8) -> u8 {
    match alpha {
        0 => 0,
        255 => channel,
        a => ((channel as u32 * 255) / a as u32).min(255) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::to_rgba;

    #[test]
    fn decodes_rgbx8888_as_rgba() {
        // Format_RGBX8888 stores R, G, B, X.
        let raw = [255, 0, 0, 0, 0, 255, 0, 0];
        assert_eq!(
            to_rgba(&raw, 2, 1, 8, 16).unwrap(),
            vec![255, 0, 0, 255, 0, 255, 0, 255]
        );
    }

    #[test]
    fn decodes_rgb32_as_bgra_in_memory() {
        // Format_RGB32 stores a 0xAARRGGBB pixel as B, G, R, X (little endian).
        assert_eq!(to_rgba(&[0, 0, 255, 255], 1, 1, 4, 4).unwrap(), vec![
            255, 0, 0, 255
        ]);
    }

    #[test]
    fn unpremultiplies_alpha32() {
        // Format_ARGB32_Premultiplied: a half-transparent red pixel.
        assert_eq!(to_rgba(&[0, 0, 128, 128], 1, 1, 4, 6).unwrap(), vec![
            255, 0, 0, 128
        ]);
    }

    #[test]
    fn rejects_unknown_format() {
        assert!(to_rgba(&[0; 4], 1, 1, 4, 99).is_err());
    }

    #[test]
    fn rejects_short_buffer() {
        assert!(to_rgba(&[0; 4], 2, 1, 8, 16).is_err());
    }
}
