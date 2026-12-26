//! Pure-Rust image metadata inspector extracting technical properties (resolution, DPI, color
//! space, ICC profile, bit depth, alpha, chroma subsampling, encoding) as well as embedded
//! **EXIF**, **IPTC-IIM**, **XMP**, and PNG text metadata with zero external binary dependencies.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, bail};
use flate2::read::ZlibDecoder;
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;
use serde::{Deserialize, Serialize};

/// Maximum file size read into memory when inspecting an image (50 MiB).
pub const MAX_INSPECT_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_DECODE_PIXELS: u64 = 64_000_000;

/// Supported standalone image file extensions.
pub const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "avif", "jxl",
];

/// Returns `true` if `path` has a supported image file extension.
pub fn is_supported_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_IMAGE_EXTENSIONS.contains(&lower.as_str())
        })
}

/// Detects the canonical MIME type of an image from its leading magic bytes.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        Some("image/bmp")
    } else if bytes.len() >= 4
        && (bytes[..4] == [b'I', b'I', 0x2A, 0x00]
            || bytes[..4] == [b'M', b'M', 0x00, 0x2A]
            || bytes[..4] == [b'I', b'I', 0x2B, 0x00]
            || bytes[..4] == [b'M', b'M', 0x00, 0x2B])
    {
        Some("image/tiff")
    } else if is_avif_magic(bytes) {
        Some("image/avif")
    } else if is_jxl_magic(bytes) {
        Some("image/jxl")
    } else {
        None
    }
}

fn is_avif_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let major = &bytes[8..12];
    if major == b"avif" || major == b"avis" {
        return true;
    }
    let box_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = if box_len >= 16 {
        box_len.min(bytes.len()).min(256)
    } else {
        bytes.len().min(64)
    };
    let mut pos = 16usize;
    while pos + 4 <= end {
        let brand = &bytes[pos..pos + 4];
        if brand == b"avif" || brand == b"avis" {
            return true;
        }
        pos += 4;
    }
    false
}

fn is_jxl_magic(bytes: &[u8]) -> bool {
    // Bare JPEG XL codestream (0xFF 0x0A) or ISOBMFF JPEG XL container box.
    (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x0A)
        || (bytes.len() >= 12
            && bytes[..12] == [0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A])
}

/// Decodes any supported raster image (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, or JPEG XL)
/// into an [`image::DynamicImage`] using pure-Rust decoders.
///
/// For AVIF (`irot`/`imir`) and JPEG XL (codestream orientation), orientation transforms are
/// already applied to the returned pixels.
pub fn decode_image_to_dynamic(bytes: &[u8]) -> anyhow::Result<image::DynamicImage> {
    let mime = detect_image_mime(bytes).ok_or_else(|| {
        anyhow::anyhow!(
            "Unsupported or unrecognized image format (supported: PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, JPEG XL)."
        )
    })?;
    match mime {
        "image/avif" => decode_avif_to_dynamic(bytes),
        "image/jxl" => decode_jxl_to_dynamic(bytes),
        _ => {
            let mut reader = image::ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .with_context(|| format!("identifying {mime} image"))?;
            let (w, h) = reader
                .into_dimensions()
                .with_context(|| format!("reading {mime} dimensions"))?;
            let pixels = u64::from(w).saturating_mul(u64::from(h));
            if pixels > MAX_DECODE_PIXELS {
                bail!(
                    "{mime} image dimensions ({w}x{h}) exceed safety limit ({MAX_DECODE_PIXELS} pixels)."
                );
            }
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(65_535);
            limits.max_image_height = Some(65_535);
            limits.max_alloc = Some(MAX_DECODE_PIXELS.saturating_mul(16));
            reader = image::ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .with_context(|| format!("identifying {mime} image"))?;
            reader.limits(limits);
            reader
                .decode()
                .with_context(|| format!("decoding {mime} image"))
        }
    }
}

/// Decodes any supported image (including AVIF and JPEG XL) and re-encodes it as PNG bytes
/// (ideal for GPUI display, PDF embedding, or vision-model wire transport).
pub fn transcode_image_to_png(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let dyn_img = decode_image_to_dynamic(bytes)?;
    let mut out = Vec::new();
    dyn_img
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .context("encoding image to PNG")?;
    Ok(out)
}

fn decode_avif_to_dynamic(bytes: &[u8]) -> anyhow::Result<image::DynamicImage> {
    let config = zenavif::DecoderConfig::new()
        .prefer_8bit(true)
        .frame_size_limit(MAX_DECODE_PIXELS as u32);
    let mut decoder = zenavif::ManagedAvifDecoder::new(bytes, &config)
        .map_err(|e| anyhow::anyhow!("initializing AVIF decoder: {e}"))?;
    let (buf, info) = decoder
        .decode_full(&zenavif::Unstoppable)
        .map_err(|e| anyhow::anyhow!("decoding AVIF image: {e}"))?;

    let w = buf.width();
    let h = buf.height();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS {
        bail!("AVIF image dimensions ({w}x{h}) are invalid or exceed safety limit.");
    }

    let fmt = buf.format();
    let channels = fmt.channels();
    let sample_kind = format!("{:?}", fmt.sample());
    let mut raw = Vec::with_capacity(buf.tight_byte_len());
    for row in buf.rows() {
        raw.extend_from_slice(row);
    }
    let samples_u8: Vec<u8> = match sample_kind.as_str() {
        "U8" => raw,
        "U16" => raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| (u16::from_ne_bytes(*c) >> 8) as u8)
            .collect(),
        other => {
            bail!("Unsupported AVIF decoded channel type: {other}");
        }
    };

    let mut dyn_img = match channels {
        1 => image::DynamicImage::ImageLuma8(
            image::GrayImage::from_raw(w, h, samples_u8)
                .ok_or_else(|| anyhow::anyhow!("AVIF grayscale buffer size mismatch"))?,
        ),
        2 => image::DynamicImage::ImageLumaA8(
            image::GrayAlphaImage::from_raw(w, h, samples_u8)
                .ok_or_else(|| anyhow::anyhow!("AVIF gray+alpha buffer size mismatch"))?,
        ),
        3 => image::DynamicImage::ImageRgb8(
            image::RgbImage::from_raw(w, h, samples_u8)
                .ok_or_else(|| anyhow::anyhow!("AVIF RGB buffer size mismatch"))?,
        ),
        4 => image::DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(w, h, samples_u8)
                .ok_or_else(|| anyhow::anyhow!("AVIF RGBA buffer size mismatch"))?,
        ),
        other => bail!("Unsupported AVIF channel count: {other}"),
    };

    // Apply ISOBMFF `irot` (CCW rotation) followed by `imir` (mirror).
    if let Some(rot) = info.rotation {
        dyn_img = match rot.angle % 360 {
            90 => dyn_img.rotate270(),
            180 => dyn_img.rotate180(),
            270 => dyn_img.rotate90(),
            _ => dyn_img,
        };
    }
    if let Some(mir) = info.mirror {
        // ISO/IEC 23008-12 §6.5.12: axis 0 = vertical (top-to-bottom), axis 1 = horizontal (left-to-right).
        dyn_img = if mir.axis == 0 {
            dyn_img.flipv()
        } else {
            dyn_img.fliph()
        };
    }

    Ok(dyn_img)
}

fn decode_jxl_to_dynamic(bytes: &[u8]) -> anyhow::Result<image::DynamicImage> {
    let mut img = jxl_oxide::JxlImage::builder()
        .read(Cursor::new(bytes))
        .map_err(|e| anyhow::anyhow!("parsing JPEG XL image: {e}"))?;
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS {
        bail!("JPEG XL image dimensions ({w}x{h}) are invalid or exceed safety limit.");
    }
    // Reject JXL files with excessive extra channels before rendering to prevent multi-GB allocations.
    if img.image_header().metadata.ec_info.len() > 2 {
        bail!(
            "JPEG XL image has {} extra channels, exceeding safety limit.",
            img.image_header().metadata.ec_info.len()
        );
    }
    // Convert CMYK JXL images to sRGB via pure-Rust moxcms so standard RGB/RGBA output works everywhere.
    if img.pixel_format().has_black() {
        img.request_color_encoding(jxl_oxide::EnumColourEncoding::srgb(
            jxl_oxide::RenderingIntent::Relative,
        ));
    }
    let render = img
        .render_frame(0)
        .map_err(|e| anyhow::anyhow!("rendering JPEG XL frame: {e}"))?;
    let mut stream = render.stream();
    let sw = stream.width();
    let sh = stream.height();
    let ch = stream.channels() as usize;
    if sw == 0 || sh == 0 || u64::from(sw) * u64::from(sh) > MAX_DECODE_PIXELS {
        bail!("JPEG XL rendered frame dimensions ({sw}x{sh}) are invalid or exceed safety limit.");
    }
    if !(1..=4).contains(&ch) {
        bail!("Unsupported JPEG XL rendered channel count: {ch}");
    }
    let total = (sw as usize)
        .checked_mul(sh as usize)
        .and_then(|p| p.checked_mul(ch))
        .ok_or_else(|| anyhow::anyhow!("JPEG XL buffer size overflow"))?;
    let mut buf = vec![0u8; total];
    stream.write_to_buffer(&mut buf);

    match ch {
        1 => Ok(image::DynamicImage::ImageLuma8(
            image::GrayImage::from_raw(sw, sh, buf)
                .ok_or_else(|| anyhow::anyhow!("JPEG XL grayscale buffer size mismatch"))?,
        )),
        2 => Ok(image::DynamicImage::ImageLumaA8(
            image::GrayAlphaImage::from_raw(sw, sh, buf)
                .ok_or_else(|| anyhow::anyhow!("JPEG XL gray+alpha buffer size mismatch"))?,
        )),
        3 => Ok(image::DynamicImage::ImageRgb8(
            image::RgbImage::from_raw(sw, sh, buf)
                .ok_or_else(|| anyhow::anyhow!("JPEG XL RGB buffer size mismatch"))?,
        )),
        4 => Ok(image::DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(sw, sh, buf)
                .ok_or_else(|| anyhow::anyhow!("JPEG XL RGBA buffer size mismatch"))?,
        )),
        other => bail!("Unsupported JPEG XL rendered channel count: {other}"),
    }
}

/// Technical image properties (dimensions, color, bit depth, subsampling, DPI, ICC profile).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageTechnicalMetadata {
    pub format: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: String,
    pub megapixels: f64,
    pub color_space: String,
    pub color_model: String,
    pub bit_depth_per_channel: Option<u8>,
    pub bits_per_pixel: Option<u16>,
    pub channels: Option<u8>,
    pub has_alpha: bool,
    pub chroma_subsampling: Option<String>,
    pub encoding: Option<String>,
    pub dpi_x: Option<f64>,
    pub dpi_y: Option<f64>,
    pub orientation: Option<String>,
    pub icc_profile: Option<String>,
    pub frame_count: Option<usize>,
}

/// Full image metadata inspection result combining technical info, EXIF, IPTC, XMP, and text chunks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageMetadata {
    pub technical: ImageTechnicalMetadata,
    pub exif: BTreeMap<String, String>,
    pub iptc: BTreeMap<String, Vec<String>>,
    pub xmp: BTreeMap<String, Vec<String>>,
    pub text_chunks: BTreeMap<String, String>,
}

/// Reads an image file from disk and extracts its technical, EXIF, IPTC, and XMP metadata.
pub fn inspect_image_file(path: &Path) -> anyhow::Result<ImageMetadata> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("inspecting image file {}", path.display()))?;
    if !meta.is_file() {
        bail!("'{}' is not a regular file.", path.display());
    }
    if meta.len() > MAX_INSPECT_IMAGE_BYTES as u64 {
        bail!(
            "Image '{}' is too large ({:.1} MiB; max {} MiB).",
            path.display(),
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_INSPECT_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_INSPECT_IMAGE_BYTES));
    std::fs::File::open(path)
        .with_context(|| format!("opening image file {}", path.display()))?
        .take(MAX_INSPECT_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading image file {}", path.display()))?;
    if bytes.len() > MAX_INSPECT_IMAGE_BYTES {
        bail!(
            "Image '{}' exceeds max size ({} MiB).",
            path.display(),
            MAX_INSPECT_IMAGE_BYTES / (1024 * 1024)
        );
    }
    inspect_image_bytes(&bytes)
}

/// Extracts technical, EXIF, IPTC, XMP, and text metadata directly from raw encoded image bytes.
pub fn inspect_image_bytes(bytes: &[u8]) -> anyhow::Result<ImageMetadata> {
    if bytes.is_empty() {
        bail!("Image payload is empty.");
    }
    let mime = detect_image_mime(bytes).ok_or_else(|| {
        anyhow::anyhow!(
            "Unsupported or unrecognized image format (supported: PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, JPEG XL)."
        )
    })?;

    let mut exif = BTreeMap::new();
    let mut iptc: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut xmp: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut text_chunks = BTreeMap::new();

    let mut tech = match mime {
        "image/jpeg" => parse_jpeg(bytes, &mut exif, &mut iptc, &mut xmp)?,
        "image/png" => parse_png(bytes, &mut exif, &mut xmp, &mut text_chunks)?,
        "image/webp" => parse_webp(bytes, &mut exif, &mut xmp)?,
        "image/gif" => parse_gif(bytes)?,
        "image/bmp" => parse_bmp(bytes)?,
        "image/tiff" => parse_tiff_image(bytes, &mut exif, &mut iptc, &mut xmp)?,
        "image/avif" => parse_avif(bytes, &mut exif, &mut iptc, &mut xmp)?,
        "image/jxl" => parse_jxl(bytes, &mut exif, &mut iptc, &mut xmp)?,
        _ => bail!("Unsupported image MIME type: {mime}"),
    };

    // Enrich technical fields from EXIF / ICC / XMP when not already populated.
    if tech.orientation.is_none()
        && let Some(o) = exif.get("Orientation")
    {
        tech.orientation = Some(o.clone());
    }
    if tech.dpi_x.is_none()
        && let Some((dx, dy)) = extract_dpi_from_exif(&exif)
    {
        tech.dpi_x = Some(dx);
        tech.dpi_y = Some(dy);
    }
    if let Some(icc) = tech.icc_profile.as_deref() {
        if let Some(named) = infer_named_colorspace_from_icc(icc) {
            tech.color_space = named;
        } else if tech.color_space == "RGB" || tech.color_space == "YCbCr" || tech.color_space == "Unknown" {
            tech.color_space = format!("ICC ({icc})");
        }
    } else if let Some(cs) = exif.get("ColorSpace")
        && (tech.color_space == "RGB" || tech.color_space == "YCbCr" || tech.color_space == "Unknown")
    {
        tech.color_space = cs.clone();
    } else if let Some(icc_xmp) = xmp.get("photoshop:ICCProfile").and_then(|v| v.first()) {
        tech.icc_profile = Some(icc_xmp.clone());
        if let Some(named) = infer_named_colorspace_from_icc(icc_xmp) {
            tech.color_space = named;
        }
    }

    if tech.width > 0 && tech.height > 0 {
        tech.aspect_ratio = format_aspect_ratio(tech.width, tech.height);
        tech.megapixels = ((tech.width as f64) * (tech.height as f64)) / 1_000_000.0;
    }

    Ok(ImageMetadata {
        technical: tech,
        exif,
        iptc,
        xmp,
        text_chunks,
    })
}

/// Formats an [`ImageMetadata`] struct into a crisp Markdown report for tool output.
pub fn format_image_metadata(label: &str, meta: &ImageMetadata) -> String {
    let t = &meta.technical;
    let mut out = format!("Image: `{label}`\n\n## Technical Metadata\n");
    out.push_str(&format!("- **Format:** {} (`{}`)\n", t.format, t.mime_type));
    out.push_str(&format!("- **File Size:** {} ({} bytes)\n", format_bytes(t.size_bytes), t.size_bytes));
    out.push_str(&format!(
        "- **Resolution:** {} × {} px ({:.2} MP, aspect {})\n",
        t.width, t.height, t.megapixels, t.aspect_ratio
    ));
    if let (Some(dx), Some(dy)) = (t.dpi_x, t.dpi_y) {
        let w_in = if dx > 0.0 { t.width as f64 / dx } else { 0.0 };
        let h_in = if dy > 0.0 { t.height as f64 / dy } else { 0.0 };
        if (dx - dy).abs() < 0.05 {
            out.push_str(&format!(
                "- **DPI / Physical Size:** {:.1} DPI ({:.2} × {:.2} in)\n",
                dx, w_in, h_in
            ));
        } else {
            out.push_str(&format!(
                "- **DPI / Physical Size:** {:.1} × {:.1} DPI ({:.2} × {:.2} in)\n",
                dx, dy, w_in, h_in
            ));
        }
    }
    out.push_str(&format!(
        "- **Color Space / Model:** {} (model: {})\n",
        t.color_space, t.color_model
    ));
    if let Some(bpc) = t.bit_depth_per_channel {
        let bpp_str = t
            .bits_per_pixel
            .map(|b| format!(", {b} bpp"))
            .unwrap_or_default();
        let ch_str = t
            .channels
            .map(|c| format!(", {c} ch"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- **Color Depth:** {bpc}-bit/channel{bpp_str}{ch_str} (alpha: {})\n",
            if t.has_alpha { "yes" } else { "no" }
        ));
    } else {
        out.push_str(&format!(
            "- **Alpha Channel:** {}\n",
            if t.has_alpha { "yes" } else { "no" }
        ));
    }
    if let Some(sub) = &t.chroma_subsampling {
        out.push_str(&format!("- **Chroma Subsampling:** {sub}\n"));
    }
    if let Some(enc) = &t.encoding {
        out.push_str(&format!("- **Encoding:** {enc}\n"));
    }
    if let Some(icc) = &t.icc_profile {
        out.push_str(&format!("- **ICC Profile:** {icc}\n"));
    }
    if let Some(ori) = &t.orientation {
        out.push_str(&format!("- **Orientation:** {ori}\n"));
    }
    if let Some(frames) = t.frame_count
        && frames > 1
    {
        out.push_str(&format!("- **Frames:** {frames} (animated)\n"));
    }

    if !meta.exif.is_empty() {
        out.push_str("\n## EXIF Metadata\n");
        for (k, v) in &meta.exif {
            out.push_str(&format!("- **{k}:** {v}\n"));
        }
    }

    if !meta.iptc.is_empty() {
        out.push_str("\n## IPTC Metadata\n");
        for (k, vals) in &meta.iptc {
            out.push_str(&format!("- **{k}:** {}\n", vals.join("; ")));
        }
    }

    if !meta.xmp.is_empty() {
        out.push_str("\n## XMP Metadata\n");
        for (k, vals) in &meta.xmp {
            out.push_str(&format!("- **{k}:** {}\n", vals.join("; ")));
        }
    }

    if !meta.text_chunks.is_empty() {
        out.push_str("\n## Embedded Text Metadata\n");
        for (k, v) in &meta.text_chunks {
            let preview: String = v.chars().take(400).collect();
            out.push_str(&format!("- **{k}:** {preview}\n"));
        }
    }

    if meta.exif.is_empty()
        && meta.iptc.is_empty()
        && meta.xmp.is_empty()
        && meta.text_chunks.is_empty()
    {
        out.push_str("\n_No embedded EXIF, IPTC, or XMP metadata present._\n");
    }

    out
}

fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn format_aspect_ratio(w: u32, h: u32) -> String {
    fn gcd(mut a: u32, mut b: u32) -> u32 {
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        a.max(1)
    }
    let g = gcd(w, h);
    let rw = w / g;
    let rh = h / g;
    let decimal = w as f64 / h as f64;
    if rw <= 32 && rh <= 32 {
        format!("{rw}:{rh} ({decimal:.2}:1)")
    } else {
        format!("{decimal:.2}:1")
    }
}

fn infer_named_colorspace_from_icc(icc_desc: &str) -> Option<String> {
    let lower = icc_desc.to_ascii_lowercase();
    if lower.contains("display p3") || lower.contains("dci-p3") || lower.contains("p3") {
        Some(format!("Display P3 ({icc_desc})"))
    } else if lower.contains("adobe rgb") || lower.contains("adobergb") {
        Some(format!("Adobe RGB ({icc_desc})"))
    } else if lower.contains("prophoto") {
        Some(format!("ProPhoto RGB ({icc_desc})"))
    } else if lower.contains("rec. 2020") || lower.contains("bt.2020") || lower.contains("rec2020") {
        Some(format!("Rec. 2020 ({icc_desc})"))
    } else if lower.contains("srgb") {
        Some(format!("sRGB ({icc_desc})"))
    } else if lower.contains("cmyk") || lower.contains("swop") || lower.contains("fogra") {
        Some(format!("CMYK ({icc_desc})"))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// JPEG parser (SOF0..SOF15 chroma subsampling & bit depth, JFIF, Adobe APP14,
// APP1 EXIF & XMP, APP2 ICC_PROFILE, APP13 Photoshop IPTC-IIM)
// ---------------------------------------------------------------------------

fn parse_jpeg(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    iptc: &mut BTreeMap<String, Vec<String>>,
    xmp: &mut BTreeMap<String, Vec<String>>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut precision: Option<u8> = None;
    let mut components: Vec<(u8, u8, u8)> = Vec::new(); // (id, h_samp, v_samp)
    let mut encoding: Option<String> = None;
    let mut dpi_x: Option<f64> = None;
    let mut dpi_y: Option<f64> = None;
    let mut adobe_transform: Option<u8> = None;
    let mut icc_chunks: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    let mut icc_total: Option<u8> = None;

    let mut i = 2usize; // skip SOI (FF D8)
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break; // EOI
            }
            continue;
        }
        if marker == 0xDA {
            // SOS — image entropy-coded data starts here; stop scanning markers.
            break;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let payload = &bytes[i + 2..i + seg_len];

        match marker {
            // APP0 JFIF
            0xE0 if payload.len() >= 14 && payload.starts_with(b"JFIF\0") => {
                let units = payload[7];
                let x_den = u16::from_be_bytes([payload[8], payload[9]]) as f64;
                let y_den = u16::from_be_bytes([payload[10], payload[11]]) as f64;
                if x_den > 0.0 && y_den > 0.0 {
                    match units {
                        1 => {
                            dpi_x = Some(x_den);
                            dpi_y = Some(y_den);
                        }
                        2 => {
                            dpi_x = Some(x_den * 2.54);
                            dpi_y = Some(y_den * 2.54);
                        }
                        _ => {}
                    }
                }
            }
            // APP1 EXIF or XMP
            0xE1 => {
                if let Some(tiff_bytes) = payload.strip_prefix(b"Exif\0\0") {
                    parse_tiff_metadata(tiff_bytes, exif, iptc, xmp, &mut None);
                } else if let Some(xmp_bytes) =
                    payload.strip_prefix(b"http://ns.adobe.com/xap/1.0/\0")
                {
                    parse_xmp_xml(xmp_bytes, xmp);
                }
            }
            // APP2 ICC_PROFILE
            0xE2 if payload.len() >= 14 && payload.starts_with(b"ICC_PROFILE\0") => {
                let seq = payload[12];
                let count = payload[13];
                if seq >= 1 && count >= 1 && seq <= count && count <= 64 {
                    icc_total = Some(count);
                    icc_chunks.insert(seq, payload[14..].to_vec());
                }
            }
            // APP13 Photoshop IRB (IPTC-IIM)
            0xED => {
                if let Some(irb) = payload.strip_prefix(b"Photoshop 3.0\0") {
                    parse_photoshop_irb(irb, iptc);
                }
            }
            // APP14 Adobe color transform
            0xEE if payload.len() >= 12 && payload.starts_with(b"Adobe") => {
                adobe_transform = Some(payload[11]);
            }
            // SOF0..SOF15 (excluding DHT=0xC4, JPG=0xC8, DAC=0xCC)
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
                if payload.len() >= 6 && width == 0 =>
            {
                precision = Some(payload[0]);
                height = u16::from_be_bytes([payload[1], payload[2]]) as u32;
                width = u16::from_be_bytes([payload[3], payload[4]]) as u32;
                let ncomp = payload[5] as usize;
                components.clear();
                for c in 0..ncomp {
                    let off = 6 + c * 3;
                    if off + 2 < payload.len() {
                        let id = payload[off];
                        let sf = payload[off + 1];
                        let h_samp = sf >> 4;
                        let v_samp = sf & 0x0F;
                        components.push((id, h_samp, v_samp));
                    }
                }
                encoding = Some(
                    match marker {
                        0xC0 => "Baseline DCT (Huffman)",
                        0xC1 => "Extended Sequential DCT (Huffman)",
                        0xC2 => "Progressive DCT (Huffman)",
                        0xC3 => "Lossless (Huffman)",
                        0xC9 => "Extended Sequential DCT (Arithmetic)",
                        0xCA => "Progressive DCT (Arithmetic)",
                        0xCB => "Lossless (Arithmetic)",
                        _ => "DCT",
                    }
                    .to_string(),
                );
            }
            _ => {}
        }
        i += seg_len;
    }

    // Reassemble multi-chunk ICC profile if present.
    let icc_profile = if let Some(total) = icc_total
        && icc_chunks.len() == total as usize
    {
        let mut combined = Vec::new();
        for seq in 1..=total {
            if let Some(chunk) = icc_chunks.get(&seq) {
                combined.extend_from_slice(chunk);
            }
        }
        parse_icc_profile_description(&combined)
    } else {
        None
    };

    let channels = (!components.is_empty()).then_some(components.len() as u8);
    let (color_model, color_space, chroma_subsampling) =
        classify_jpeg_color_and_subsampling(&components, adobe_transform);
    let bits_per_pixel = precision
        .zip(channels)
        .map(|(p, c)| u16::from(p) * u16::from(c));

    Ok(ImageTechnicalMetadata {
        format: "JPEG".to_string(),
        mime_type: "image/jpeg".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space,
        color_model,
        bit_depth_per_channel: precision,
        bits_per_pixel,
        channels,
        has_alpha: false,
        chroma_subsampling,
        encoding,
        dpi_x,
        dpi_y,
        orientation: None,
        icc_profile,
        frame_count: Some(1),
    })
}

fn classify_jpeg_color_and_subsampling(
    components: &[(u8, u8, u8)],
    adobe_transform: Option<u8>,
) -> (String, String, Option<String>) {
    match components.len() {
        1 => (
            "Grayscale".to_string(),
            "Grayscale".to_string(),
            Some("None (Grayscale)".to_string()),
        ),
        3 => {
            let is_rgb = adobe_transform == Some(0)
                || (components[0].0 == b'R' && components[1].0 == b'G' && components[2].0 == b'B');
            if is_rgb {
                (
                    "RGB".to_string(),
                    "RGB".to_string(),
                    Some("None (RGB)".to_string()),
                )
            } else {
                let (_, h0, v0) = components[0];
                let (_, h1, v1) = components[1];
                let (_, h2, v2) = components[2];
                let sub = if h1 == h2 && v1 == v2 && h1 > 0 && v1 > 0 {
                    match (h0, v0, h1, v1) {
                        (a, b, c, d) if a == c && b == d => "4:4:4".to_string(),
                        (a, b, c, d) if a == 2 * c && b == d => "4:2:2".to_string(),
                        (a, b, c, d) if a == 2 * c && b == 2 * d => "4:2:0".to_string(),
                        (a, b, c, d) if a == c && b == 2 * d => "4:4:0".to_string(),
                        (a, b, c, d) if a == 4 * c && b == d => "4:1:1".to_string(),
                        (a, b, c, d) if a == 4 * c && b == 2 * d => "4:1:0".to_string(),
                        _ => format!("{h0}x{v0} / {h1}x{v1} / {h2}x{v2}"),
                    }
                } else {
                    format!("{h0}x{v0} / {h1}x{v1} / {h2}x{v2}")
                };
                ("YCbCr".to_string(), "YCbCr".to_string(), Some(sub))
            }
        }
        4 => {
            let model = if adobe_transform == Some(2) {
                "YCCK"
            } else {
                "CMYK"
            };
            let (_, h0, v0) = components[0];
            let (_, h1, v1) = components[1];
            let sub = if h0 == h1 && v0 == v1 {
                "4:4:4:4".to_string()
            } else if h0 == 2 * h1 && v0 == 2 * v1 {
                "4:2:0:4".to_string()
            } else if h0 == 2 * h1 && v0 == v1 {
                "4:2:2:4".to_string()
            } else {
                format!("{h0}x{v0} / {h1}x{v1}")
            };
            (model.to_string(), model.to_string(), Some(sub))
        }
        _ => ("Unknown".to_string(), "Unknown".to_string(), None),
    }
}

// ---------------------------------------------------------------------------
// PNG parser (IHDR, pHYs, sRGB, gAMA, cHRM, iCCP, eXIf, tEXt, iTXt, acTL)
// ---------------------------------------------------------------------------

fn parse_png(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    xmp: &mut BTreeMap<String, Vec<String>>,
    text_chunks: &mut BTreeMap<String, String>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    if bytes.len() < 33 {
        bail!("Truncated PNG header.");
    }
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth: Option<u8> = None;
    let mut color_type: Option<u8> = None;
    let mut interlace = 0u8;
    let mut dpi_x: Option<f64> = None;
    let mut dpi_y: Option<f64> = None;
    let mut srgb_intent: Option<u8> = None;
    let mut icc_profile: Option<String> = None;
    let mut has_trns = false;
    let mut frame_count: Option<usize> = Some(1);
    let mut text_budget_remaining: usize = 4 * 1024 * 1024;

    let mut pos = 8usize; // skip PNG signature
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            break;
        };
        if data_end + 4 > bytes.len() {
            break;
        }
        let data = &bytes[data_start..data_end];

        match chunk_type {
            b"IHDR" if data.len() >= 13 => {
                width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                bit_depth = Some(data[8]);
                color_type = Some(data[9]);
                interlace = data[12];
            }
            b"pHYs" if data.len() >= 9 => {
                let px_x = u32::from_be_bytes(data[0..4].try_into().unwrap());
                let px_y = u32::from_be_bytes(data[4..8].try_into().unwrap());
                let unit = data[8];
                if unit == 1 && px_x > 0 && px_y > 0 {
                    dpi_x = Some(px_x as f64 * 0.0254);
                    dpi_y = Some(px_y as f64 * 0.0254);
                }
            }
            b"sRGB" if !data.is_empty() => {
                srgb_intent = Some(data[0]);
            }
            b"tRNS" => {
                has_trns = true;
            }
            b"acTL" if data.len() >= 4 => {
                let n = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
                if n > 0 {
                    frame_count = Some(n);
                }
            }
            b"iCCP" if icc_profile.is_none() => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let name = String::from_utf8_lossy(&data[..nul]).trim().to_string();
                    let mut parsed_desc = None;
                    if nul + 2 < data.len() && data[nul + 1] == 0 {
                        // Zlib-compressed ICC profile
                        let dec = ZlibDecoder::new(&data[nul + 2..]);
                        let mut raw_icc = Vec::new();
                        if dec.take(2 * 1024 * 1024).read_to_end(&mut raw_icc).is_ok() {
                            parsed_desc = parse_icc_profile_description(&raw_icc);
                        }
                    }
                    icc_profile = parsed_desc.or_else(|| (!name.is_empty()).then_some(name));
                }
            }
            b"eXIf" => {
                let mut dummy_iptc = BTreeMap::new();
                let mut dummy_xmp = BTreeMap::new();
                parse_tiff_metadata(data, exif, &mut dummy_iptc, &mut dummy_xmp, &mut None);
            }
            b"tEXt" => {
                if text_budget_remaining > 0
                    && let Some(nul) = data.iter().position(|&b| b == 0)
                {
                    let key = String::from_utf8_lossy(&data[..nul]).trim().to_string();
                    let val_slice = &data[nul + 1..];
                    let take_len = val_slice.len().min(text_budget_remaining);
                    text_budget_remaining = text_budget_remaining.saturating_sub(take_len);
                    let val = String::from_utf8_lossy(&val_slice[..take_len])
                        .trim()
                        .to_string();
                    if !key.is_empty() && !val.is_empty() {
                        text_chunks.insert(key, val);
                    }
                }
            }
            b"iTXt" => {
                if text_budget_remaining > 0
                    && let Some(nul1) = data.iter().position(|&b| b == 0)
                {
                    let key = String::from_utf8_lossy(&data[..nul1]).trim().to_string();
                    if nul1 + 3 <= data.len() {
                        let comp_flag = data[nul1 + 1];
                        let rest = &data[nul1 + 3..];
                        // Skip language tag + NUL + translated keyword + NUL
                        if let Some(nul2) = rest.iter().position(|&b| b == 0) {
                            let rest2 = &rest[nul2 + 1..];
                            if let Some(nul3) = rest2.iter().position(|&b| b == 0) {
                                let raw_val = &rest2[nul3 + 1..];
                                let cap = text_budget_remaining.min(2 * 1024 * 1024);
                                let decoded_bytes = if comp_flag == 1 {
                                    let dec = ZlibDecoder::new(raw_val);
                                    let mut out = Vec::new();
                                    let _ = dec.take(cap as u64).read_to_end(&mut out);
                                    out
                                } else {
                                    raw_val[..raw_val.len().min(cap)].to_vec()
                                };
                                text_budget_remaining =
                                    text_budget_remaining.saturating_sub(decoded_bytes.len());
                                if key == "XML:com.adobe.xmp" {
                                    parse_xmp_xml(&decoded_bytes, xmp);
                                } else if !key.is_empty() {
                                    let val =
                                        String::from_utf8_lossy(&decoded_bytes).trim().to_string();
                                    if !val.is_empty() {
                                        text_chunks.insert(key, val);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4; // skip 4-byte CRC
    }

    let (color_model, channels, has_alpha_ct) = match color_type {
        Some(0) => ("Grayscale", Some(1u8), false),
        Some(2) => ("RGB", Some(3u8), false),
        Some(3) => ("Indexed", Some(1u8), false),
        Some(4) => ("Grayscale+Alpha", Some(2u8), true),
        Some(6) => ("RGBA", Some(4u8), true),
        _ => ("Unknown", None, false),
    };
    let has_alpha = has_alpha_ct || has_trns;
    let color_space = if srgb_intent.is_some() {
        "sRGB".to_string()
    } else if color_type == Some(0) || color_type == Some(4) {
        "Grayscale".to_string()
    } else {
        "RGB".to_string()
    };
    let bits_per_pixel = bit_depth
        .zip(channels)
        .map(|(bd, ch)| u16::from(bd) * u16::from(ch));
    let encoding = Some(if interlace == 1 {
        "Deflate (Adam7 interlaced)".to_string()
    } else {
        "Deflate (non-interlaced)".to_string()
    });

    Ok(ImageTechnicalMetadata {
        format: "PNG".to_string(),
        mime_type: "image/png".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space,
        color_model: color_model.to_string(),
        bit_depth_per_channel: bit_depth,
        bits_per_pixel,
        channels,
        has_alpha,
        chroma_subsampling: Some(format!("None ({color_model})")),
        encoding,
        dpi_x,
        dpi_y,
        orientation: None,
        icc_profile,
        frame_count,
    })
}

// ---------------------------------------------------------------------------
// WebP parser (RIFF chunks: VP8X, VP8 , VP8L, ICCP, EXIF, XMP , ANMF)
// ---------------------------------------------------------------------------

fn parse_webp(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    xmp: &mut BTreeMap<String, Vec<String>>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut has_alpha = false;
    let mut is_lossless = false;
    let mut is_lossy = false;
    let mut icc_profile: Option<String> = None;
    let mut frames = 0usize;

    let mut pos = 12usize; // skip "RIFF" + size + "WEBP"
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(chunk_len) else {
            break;
        };
        if data_end > bytes.len() {
            break;
        }
        let data = &bytes[data_start..data_end];
        match fourcc {
            b"VP8X" if data.len() >= 10 => {
                let flags = data[0];
                has_alpha = (flags & 0x10) != 0;
                width = 1 + (data[4] as u32 | ((data[5] as u32) << 8) | ((data[6] as u32) << 16));
                height = 1 + (data[7] as u32 | ((data[8] as u32) << 8) | ((data[9] as u32) << 16));
            }
            b"VP8 " if data.len() >= 10 => {
                is_lossy = true;
                if width == 0 && data[3..6] == [0x9d, 0x01, 0x2a] {
                    width = (u16::from_le_bytes([data[6], data[7]]) & 0x3fff) as u32;
                    height = (u16::from_le_bytes([data[8], data[9]]) & 0x3fff) as u32;
                }
            }
            b"VP8L" if data.len() >= 5 && data[0] == 0x2f => {
                is_lossless = true;
                let bits = u32::from_le_bytes(data[1..5].try_into().unwrap());
                if width == 0 {
                    width = (bits & 0x3fff) + 1;
                    height = ((bits >> 14) & 0x3fff) + 1;
                }
                if ((bits >> 28) & 1) != 0 {
                    has_alpha = true;
                }
            }
            b"ICCP" => {
                icc_profile = parse_icc_profile_description(data);
            }
            b"EXIF" => {
                let raw = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
                let mut dummy_iptc = BTreeMap::new();
                let mut dummy_xmp = BTreeMap::new();
                parse_tiff_metadata(raw, exif, &mut dummy_iptc, &mut dummy_xmp, &mut None);
            }
            b"XMP " => {
                parse_xmp_xml(data, xmp);
            }
            b"ANMF" => {
                frames += 1;
            }
            _ => {}
        }
        // RIFF chunks are padded to even byte boundaries.
        pos = data_end + (chunk_len & 1);
    }

    let (color_model, color_space, chroma_subsampling, encoding, channels) = if is_lossless && !is_lossy {
        let model = if has_alpha { "RGBA" } else { "RGB" };
        (
            model.to_string(),
            "sRGB".to_string(),
            Some(format!("None ({model})")),
            Some("VP8L (lossless)".to_string()),
            Some(if has_alpha { 4u8 } else { 3u8 }),
        )
    } else {
        let model = if has_alpha { "YCbCr+Alpha" } else { "YCbCr" };
        (
            model.to_string(),
            "YCbCr".to_string(),
            Some("4:2:0".to_string()),
            Some("VP8 (lossy)".to_string()),
            Some(if has_alpha { 4u8 } else { 3u8 }),
        )
    };
    let bits_per_pixel = channels.map(|c| u16::from(c) * 8);

    Ok(ImageTechnicalMetadata {
        format: "WebP".to_string(),
        mime_type: "image/webp".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space,
        color_model,
        bit_depth_per_channel: Some(8),
        bits_per_pixel,
        channels,
        has_alpha,
        chroma_subsampling,
        encoding,
        dpi_x: None,
        dpi_y: None,
        orientation: None,
        icc_profile,
        frame_count: Some(frames.max(1)),
    })
}

// ---------------------------------------------------------------------------
// GIF & BMP parsers
// ---------------------------------------------------------------------------

fn parse_gif(bytes: &[u8]) -> anyhow::Result<ImageTechnicalMetadata> {
    if bytes.len() < 13 {
        bail!("Truncated GIF header.");
    }
    let version = String::from_utf8_lossy(&bytes[..6]).to_string();
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    let packed = bytes[10];
    let color_res = ((packed >> 4) & 0x07) + 1;

    // Count image descriptors (0x2C) roughly by walking blocks so we detect animated GIFs.
    let mut frames = 0usize;
    let mut has_alpha = false;
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_size = 3 * (1usize << ((packed & 0x07) + 1));
        pos = pos.saturating_add(gct_size);
    }
    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => break, // Trailer
            0x21 => {
                // Extension block
                if pos + 2 >= bytes.len() {
                    break;
                }
                let label = bytes[pos + 1];
                if label == 0xF9 && pos + 4 < bytes.len() && (bytes[pos + 3] & 0x01) != 0 {
                    has_alpha = true;
                }
                pos += 2;
                while pos < bytes.len() {
                    let sub_len = bytes[pos] as usize;
                    pos += 1;
                    if sub_len == 0 {
                        break;
                    }
                    pos = pos.saturating_add(sub_len);
                }
            }
            0x2C => {
                frames += 1;
                if pos + 10 > bytes.len() {
                    break;
                }
                let l_packed = bytes[pos + 9];
                pos += 10;
                if (l_packed & 0x80) != 0 {
                    let lct_size = 3 * (1usize << ((l_packed & 0x07) + 1));
                    pos = pos.saturating_add(lct_size);
                }
                if pos >= bytes.len() {
                    break;
                }
                pos += 1; // LZW minimum code size
                while pos < bytes.len() {
                    let sub_len = bytes[pos] as usize;
                    pos += 1;
                    if sub_len == 0 {
                        break;
                    }
                    pos = pos.saturating_add(sub_len);
                }
            }
            _ => break,
        }
    }

    Ok(ImageTechnicalMetadata {
        format: "GIF".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space: "sRGB".to_string(),
        color_model: "Indexed".to_string(),
        bit_depth_per_channel: Some(color_res),
        bits_per_pixel: Some(8),
        channels: Some(1),
        has_alpha,
        chroma_subsampling: Some("None (Indexed)".to_string()),
        encoding: Some(format!("{version} (LZW)")),
        dpi_x: None,
        dpi_y: None,
        orientation: None,
        icc_profile: None,
        frame_count: Some(frames.max(1)),
    })
}

fn parse_bmp(bytes: &[u8]) -> anyhow::Result<ImageTechnicalMetadata> {
    if bytes.len() < 30 {
        bail!("Truncated BMP header.");
    }
    let width = i32::from_le_bytes(bytes[18..22].try_into().unwrap()).unsigned_abs();
    let height = i32::from_le_bytes(bytes[22..26].try_into().unwrap()).unsigned_abs();
    let bpp = u16::from_le_bytes([bytes[28], bytes[29]]);
    let (dpi_x, dpi_y) = if bytes.len() >= 46 {
        let ppm_x = i32::from_le_bytes(bytes[38..42].try_into().unwrap());
        let ppm_y = i32::from_le_bytes(bytes[42..46].try_into().unwrap());
        if ppm_x > 0 && ppm_y > 0 {
            (Some(ppm_x as f64 * 0.0254), Some(ppm_y as f64 * 0.0254))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let has_alpha = bpp == 32;
    let channels = match bpp {
        1 | 4 | 8 => Some(1u8),
        24 => Some(3u8),
        32 => Some(4u8),
        _ => None,
    };
    let color_model = match bpp {
        1 | 4 | 8 => "Indexed",
        32 => "RGBA",
        _ => "RGB",
    };

    Ok(ImageTechnicalMetadata {
        format: "BMP".to_string(),
        mime_type: "image/bmp".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space: "sRGB".to_string(),
        color_model: color_model.to_string(),
        bit_depth_per_channel: Some(if bpp >= 24 { 8 } else { bpp as u8 }),
        bits_per_pixel: Some(bpp),
        channels,
        has_alpha,
        chroma_subsampling: Some(format!("None ({color_model})")),
        encoding: Some("Uncompressed / DIB".to_string()),
        dpi_x,
        dpi_y,
        orientation: None,
        icc_profile: None,
        frame_count: Some(1),
    })
}

// ---------------------------------------------------------------------------
// TIFF image + shared TIFF/EXIF IFD parser (II / MM)
// ---------------------------------------------------------------------------

fn parse_tiff_image(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    iptc: &mut BTreeMap<String, Vec<String>>,
    xmp: &mut BTreeMap<String, Vec<String>>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    let mut icc_profile = None;
    let info = parse_tiff_metadata(bytes, exif, iptc, xmp, &mut icc_profile);
    let width = info.width.unwrap_or(0);
    let height = info.height.unwrap_or(0);
    let channels = info.samples_per_pixel.map(|s| s as u8);
    let bpc = info.bits_per_sample.first().copied().map(|b| b as u8);
    let bpp = if !info.bits_per_sample.is_empty() {
        Some(
            info.bits_per_sample
                .iter()
                .copied()
                .fold(0u16, u16::saturating_add),
        )
    } else {
        bpc.zip(channels).map(|(b, c)| u16::from(b) * u16::from(c))
    };
    let (color_model, color_space) = match info.photometric {
        Some(0 | 1) => ("Grayscale", "Grayscale"),
        Some(2) => ("RGB", "RGB"),
        Some(3) => ("Indexed", "RGB"),
        Some(5) => ("CMYK", "CMYK"),
        Some(6) => ("YCbCr", "YCbCr"),
        Some(8) => ("CIELab", "CIELab"),
        _ => ("RGB", "RGB"),
    };
    let has_alpha = info.extra_samples.is_some_and(|e| e > 0)
        || (color_model == "RGB" && channels == Some(4))
        || (color_model == "Grayscale" && channels == Some(2));
    let endian = if bytes.starts_with(b"II") {
        "TIFF (Little-Endian)"
    } else {
        "TIFF (Big-Endian)"
    };
    let encoding = info
        .compression
        .map(|c| format!("{endian}, {c}"))
        .or_else(|| Some(endian.to_string()));

    Ok(ImageTechnicalMetadata {
        format: "TIFF".to_string(),
        mime_type: "image/tiff".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space: color_space.to_string(),
        color_model: color_model.to_string(),
        bit_depth_per_channel: bpc,
        bits_per_pixel: bpp,
        channels,
        has_alpha,
        chroma_subsampling: info.ycbcr_subsampling.or_else(|| {
            Some(format!("None ({color_model})"))
        }),
        encoding,
        dpi_x: None,
        dpi_y: None,
        orientation: None,
        icc_profile,
        frame_count: Some(1),
    })
}

// ---------------------------------------------------------------------------
// AVIF metadata parser (pure Rust via `zenavif` header probe: no pixel decode)
// ---------------------------------------------------------------------------

fn parse_avif(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    iptc: &mut BTreeMap<String, Vec<String>>,
    xmp: &mut BTreeMap<String, Vec<String>>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    let config = zenavif::DecoderConfig::new();
    let decoder = zenavif::ManagedAvifDecoder::new(bytes, &config)
        .map_err(|e| anyhow::anyhow!("parsing AVIF container: {e}"))?;
    let info = decoder
        .probe_info()
        .map_err(|e| anyhow::anyhow!("probing AVIF metadata: {e}"))?;

    if let Some(ref exif_bytes) = info.exif {
        parse_tiff_metadata(exif_bytes, exif, iptc, xmp, &mut None);
    }
    if let Some(ref xmp_bytes) = info.xmp {
        parse_xmp_xml(xmp_bytes, xmp);
    }

    let icc_profile = info
        .icc_profile
        .as_deref()
        .and_then(parse_icc_profile_description);

    let is_identity = info.matrix_coefficients == zenavif::MatrixCoefficients::IDENTITY;
    let color_model = match (info.monochrome, is_identity, info.has_alpha) {
        (true, _, true) => "Grayscale+Alpha",
        (true, _, false) => "Grayscale",
        (false, true, true) => "RGBA",
        (false, true, false) => "RGB",
        (false, false, true) => "YCbCr+Alpha",
        (false, false, false) => "YCbCr",
    };

    let chroma_subsampling = Some(match info.chroma_sampling {
        zenavif::ChromaSampling::Cs420 => "4:2:0".to_string(),
        zenavif::ChromaSampling::Cs422 => "4:2:2".to_string(),
        zenavif::ChromaSampling::Cs444 => {
            if is_identity {
                "None (RGB)".to_string()
            } else {
                "4:4:4".to_string()
            }
        }
        zenavif::ChromaSampling::Monochrome => "None (Grayscale)".to_string(),
    });

    let primaries_name = match info.color_primaries {
        zenavif::ColorPrimaries::BT709 => "BT.709 / sRGB",
        zenavif::ColorPrimaries::BT2020 => "Rec. 2020",
        zenavif::ColorPrimaries::SMPTE432 => "Display P3",
        zenavif::ColorPrimaries::SMPTE431 => "DCI-P3",
        zenavif::ColorPrimaries::BT601 => "BT.601",
        zenavif::ColorPrimaries::XYZ => "CIE XYZ",
        _ => {
            if info.monochrome {
                "Grayscale"
            } else {
                "YCbCr"
            }
        }
    };
    let transfer_note = match info.transfer_characteristics {
        zenavif::TransferCharacteristics::SRGB => Some("sRGB"),
        zenavif::TransferCharacteristics::SMPTE2084 => Some("PQ / HDR10"),
        zenavif::TransferCharacteristics::HLG => Some("HLG HDR"),
        zenavif::TransferCharacteristics::LINEAR => Some("Linear"),
        zenavif::TransferCharacteristics::BT709 => Some("BT.709"),
        _ => None,
    };
    let range_note = match info.color_range {
        zenavif::ColorRange::Full => "full range",
        zenavif::ColorRange::Limited => "limited range",
    };
    let color_space = match transfer_note {
        Some(tf) if primaries_name.contains(tf) => format!("{primaries_name} ({range_note})"),
        Some(tf) => format!("{primaries_name} ({tf}, {range_note})"),
        None => format!("{primaries_name} ({range_note})"),
    };

    let channels = (if info.monochrome { 1u8 } else { 3u8 }) + u8::from(info.has_alpha);
    let bit_depth = (info.bit_depth > 0).then_some(info.bit_depth);
    let bits_per_pixel = bit_depth.map(|b| u16::from(b) * u16::from(channels));

    let mut enc_parts = vec!["AV1 (ISOBMFF)".to_string()];
    if info.gain_map.is_some() {
        enc_parts.push("ISO 21496-1 HDR Gain Map".to_string());
    }
    if info.depth_map.is_some() {
        enc_parts.push("Depth Map".to_string());
    }
    let encoding = Some(enc_parts.join(" + "));

    let orientation = match (info.rotation, info.mirror) {
        (Some(rot), Some(mir)) => Some(format!(
            "Rotate {}° CCW, mirror {}",
            rot.angle,
            if mir.axis == 0 { "vertical" } else { "horizontal" }
        )),
        (Some(rot), None) if rot.angle % 360 != 0 => Some(format!("Rotate {}° CCW", rot.angle)),
        (None, Some(mir)) => Some(format!(
            "Mirror {}",
            if mir.axis == 0 { "vertical" } else { "horizontal" }
        )),
        _ => None,
    };

    Ok(ImageTechnicalMetadata {
        format: "AVIF".to_string(),
        mime_type: "image/avif".to_string(),
        size_bytes: bytes.len(),
        width: info.width,
        height: info.height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space,
        color_model: color_model.to_string(),
        bit_depth_per_channel: bit_depth,
        bits_per_pixel,
        channels: Some(channels),
        has_alpha: info.has_alpha,
        chroma_subsampling,
        encoding,
        dpi_x: None,
        dpi_y: None,
        orientation,
        icc_profile,
        frame_count: Some(1),
    })
}

// ---------------------------------------------------------------------------
// JPEG XL metadata parser (pure Rust via `jxl-oxide`: codestream + ISOBMFF + brob)
// ---------------------------------------------------------------------------

fn parse_jxl(
    bytes: &[u8],
    exif: &mut BTreeMap<String, String>,
    iptc: &mut BTreeMap<String, Vec<String>>,
    xmp: &mut BTreeMap<String, Vec<String>>,
) -> anyhow::Result<ImageTechnicalMetadata> {
    let img = jxl_oxide::JxlImage::builder()
        .read(Cursor::new(bytes))
        .map_err(|e| anyhow::anyhow!("parsing JPEG XL image: {e}"))?;

    // Extract EXIF and XMP from container boxes (including Brotli-compressed `brob` boxes).
    if let Ok(jxl_oxide::AuxBoxData::Data(raw_exif)) = img.aux_boxes().first_exif() {
        let off = raw_exif.tiff_header_offset() as usize;
        if off < raw_exif.payload().len() {
            parse_tiff_metadata(&raw_exif.payload()[off..], exif, iptc, xmp, &mut None);
        }
    }
    if let jxl_oxide::AuxBoxData::Data(xml_bytes) = img.aux_boxes().first_xml() {
        parse_xmp_xml(xml_bytes, xmp);
    }

    let header = img.image_header();
    let meta = &header.metadata;
    let width = img.width();
    let height = img.height();

    let icc_profile = img
        .original_icc()
        .and_then(parse_icc_profile_description);

    let (bpc, sample_kind) = match meta.bit_depth {
        jxl_oxide::image::BitDepth::IntegerSample { bits_per_sample } => {
            (u8::try_from(bits_per_sample).ok(), format!("{bits_per_sample}-bit int"))
        }
        jxl_oxide::image::BitDepth::FloatSample { bits_per_sample, .. } => {
            (u8::try_from(bits_per_sample).ok(), format!("{bits_per_sample}-bit float"))
        }
    };

    let pix_fmt = img.pixel_format();
    let (color_model, channels, has_alpha) = match pix_fmt {
        jxl_oxide::PixelFormat::Gray => ("Grayscale", 1u8, false),
        jxl_oxide::PixelFormat::Graya => ("Grayscale+Alpha", 2u8, true),
        jxl_oxide::PixelFormat::Rgb => ("RGB", 3u8, false),
        jxl_oxide::PixelFormat::Rgba => ("RGBA", 4u8, true),
        jxl_oxide::PixelFormat::Cmyk => ("CMYK", 4u8, false),
        jxl_oxide::PixelFormat::Cmyka => ("CMYKA", 5u8, true),
    };
    let bits_per_pixel = bpc.map(|b| u16::from(b) * u16::from(channels));

    let color_space = format_jxl_color_space(&meta.colour_encoding, img.hdr_type());
    let chroma_subsampling = Some(if meta.xyb_encoded {
        "None (XYB)".to_string()
    } else {
        format!("None ({color_model})")
    });

    let container_kind = if bytes.starts_with(&[0xFF, 0x0A]) {
        "bare codestream"
    } else {
        "ISOBMFF container"
    };
    let mut enc_parts = vec![
        format!("JPEG XL ({container_kind}, {sample_kind})"),
        if meta.xyb_encoded {
            "XYB".to_string()
        } else {
            "modular/direct".to_string()
        },
    ];
    if meta.animation.is_some() {
        enc_parts.push("animated".to_string());
    }
    let encoding = Some(enc_parts.join(", "));
    let orientation = Some(format_orientation(meta.orientation));

    Ok(ImageTechnicalMetadata {
        format: "JPEG XL".to_string(),
        mime_type: "image/jxl".to_string(),
        size_bytes: bytes.len(),
        width,
        height,
        aspect_ratio: String::new(),
        megapixels: 0.0,
        color_space,
        color_model: color_model.to_string(),
        bit_depth_per_channel: bpc,
        bits_per_pixel,
        channels: Some(channels),
        has_alpha,
        chroma_subsampling,
        encoding,
        dpi_x: None,
        dpi_y: None,
        orientation,
        icc_profile,
        frame_count: Some(img.num_loaded_keyframes().max(1)),
    })
}

fn format_jxl_color_space(
    enc: &jxl_oxide::color::ColourEncoding,
    hdr: Option<jxl_oxide::HdrType>,
) -> String {
    use jxl_oxide::color::{ColourEncoding, ColourSpace, Primaries, TransferFunction};
    match enc {
        ColourEncoding::IccProfile(cs) => match cs {
            ColourSpace::Grey => "Grayscale (ICC)".to_string(),
            ColourSpace::Xyb => "XYB (ICC)".to_string(),
            _ => "RGB (ICC)".to_string(),
        },
        ColourEncoding::Enum(e) => {
            if e.colour_space == ColourSpace::Grey {
                return "Grayscale".to_string();
            }
            if e.colour_space == ColourSpace::Xyb {
                return "XYB".to_string();
            }
            let gamut = match e.primaries {
                Primaries::Srgb => "sRGB",
                Primaries::P3 => "Display P3",
                Primaries::Bt2100 => "Rec. 2020 / BT.2100",
                Primaries::Custom { .. } => "Custom RGB",
            };
            let tf = match (hdr, &e.tf) {
                (Some(jxl_oxide::HdrType::Pq), _) | (_, TransferFunction::Pq) => Some("PQ / HDR10"),
                (Some(jxl_oxide::HdrType::Hlg), _) | (_, TransferFunction::Hlg) => Some("HLG HDR"),
                (_, TransferFunction::Linear) => Some("Linear"),
                (_, TransferFunction::Bt709) => Some("BT.709"),
                (_, TransferFunction::Srgb) => None,
                _ => None,
            };
            match tf {
                Some(t) => format!("{gamut} ({t})"),
                None => gamut.to_string(),
            }
        }
    }
}

#[derive(Default)]
struct TiffBasicInfo {
    width: Option<u32>,
    height: Option<u32>,
    bits_per_sample: Vec<u16>,
    samples_per_pixel: Option<u16>,
    photometric: Option<u16>,
    extra_samples: Option<u16>,
    compression: Option<String>,
    ycbcr_subsampling: Option<String>,
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, b: &[u8]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes([b[0], b[1]]),
            Self::Big => u16::from_be_bytes([b[0], b[1]]),
        }
    }
    fn u32(self, b: &[u8]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::Big => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        }
    }
    fn i32(self, b: &[u8]) -> i32 {
        match self {
            Self::Little => i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::Big => i32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        }
    }
}

fn parse_tiff_metadata(
    data: &[u8],
    exif: &mut BTreeMap<String, String>,
    iptc: &mut BTreeMap<String, Vec<String>>,
    xmp: &mut BTreeMap<String, Vec<String>>,
    icc_profile: &mut Option<String>,
) -> TiffBasicInfo {
    let mut basic = TiffBasicInfo::default();
    if data.len() < 8 {
        return basic;
    }
    let endian = if &data[0..2] == b"II" {
        Endian::Little
    } else if &data[0..2] == b"MM" {
        Endian::Big
    } else {
        return basic;
    };
    if endian.u16(&data[2..4]) != 42 {
        return basic;
    }
    let ifd0_off = endian.u32(&data[4..8]) as usize;
    let mut exif_ifd_off: Option<usize> = None;
    let mut gps_ifd_off: Option<usize> = None;
    let mut parsed_xmp = false;
    let mut parsed_iptc = false;

    read_ifd(data, endian, ifd0_off, |tag, ty, count, raw| match tag {
        0x0100 => basic.width = read_u32_val(endian, ty, raw),
        0x0101 => basic.height = read_u32_val(endian, ty, raw),
        0x0102 => basic.bits_per_sample = read_u16_list(endian, ty, count, raw),
        0x0103 => {
            if let Some(v) = read_u32_val(endian, ty, raw) {
                basic.compression = Some(
                    match v {
                        1 => "Uncompressed",
                        5 => "LZW",
                        6 | 7 => "JPEG",
                        8 | 32946 => "Deflate",
                        32773 => "PackBits",
                        _ => "Other",
                    }
                    .to_string(),
                );
            }
        }
        0x0106 => basic.photometric = read_u32_val(endian, ty, raw).map(|v| v as u16),
        0x010E => insert_ascii(exif, "ImageDescription", raw),
        0x010F => insert_ascii(exif, "Make", raw),
        0x0110 => insert_ascii(exif, "Model", raw),
        0x0112 => {
            if let Some(o) = read_u32_val(endian, ty, raw) {
                exif.insert("Orientation".to_string(), format_orientation(o));
            }
        }
        0x0115 => basic.samples_per_pixel = read_u32_val(endian, ty, raw).map(|v| v as u16),
        0x011A => {
            if let Some(r) = read_urational(endian, raw) {
                exif.insert("XResolution".to_string(), format!("{r:.2}"));
            }
        }
        0x011B => {
            if let Some(r) = read_urational(endian, raw) {
                exif.insert("YResolution".to_string(), format!("{r:.2}"));
            }
        }
        0x0128 => {
            if let Some(u) = read_u32_val(endian, ty, raw) {
                let label = match u {
                    2 => "inches",
                    3 => "cm",
                    _ => "none",
                };
                exif.insert("ResolutionUnit".to_string(), label.to_string());
            }
        }
        0x0131 => insert_ascii(exif, "Software", raw),
        0x0132 => insert_ascii(exif, "DateTime", raw),
        0x013B => insert_ascii(exif, "Artist", raw),
        0x0152 => basic.extra_samples = read_u32_val(endian, ty, raw).map(|v| v as u16),
        0x0212 => {
            let vals = read_u16_list(endian, ty, count, raw);
            if vals.len() >= 2 {
                basic.ycbcr_subsampling = Some(match (vals[0], vals[1]) {
                    (1, 1) => "4:4:4".to_string(),
                    (2, 1) => "4:2:2".to_string(),
                    (2, 2) => "4:2:0".to_string(),
                    (4, 1) => "4:1:1".to_string(),
                    (a, b) => format!("{a}x{b}"),
                });
            }
        }
        0x02BC => {
            if !parsed_xmp {
                parsed_xmp = true;
                parse_xmp_xml(raw, xmp); // Tag 700: XMP
            }
        }
        0x8298 => insert_ascii(exif, "Copyright", raw),
        0x83BB => {
            if !parsed_iptc {
                parsed_iptc = true;
                parse_iptc_iim(raw, iptc); // Tag 33723: IPTC/NAA
            }
        }
        0x8773 => {
            // Tag 34675: ICC Profile
            if icc_profile.is_none() {
                *icc_profile = parse_icc_profile_description(raw);
            }
        }
        0x8769 => exif_ifd_off = read_u32_val(endian, ty, raw).map(|v| v as usize),
        0x8825 => gps_ifd_off = read_u32_val(endian, ty, raw).map(|v| v as usize),
        _ => {}
    });

    if let Some(off) = exif_ifd_off {
        read_ifd(data, endian, off, |tag, ty, count, raw| match tag {
            0x829A => {
                if let Some((num, den)) = read_urational_pair(endian, raw) {
                    exif.insert("ExposureTime".to_string(), format_exposure_time(num, den));
                }
            }
            0x829D => {
                if let Some(f) = read_urational(endian, raw) {
                    exif.insert("FNumber".to_string(), format!("f/{f:.1}"));
                }
            }
            0x8822 => {
                if let Some(p) = read_u32_val(endian, ty, raw) {
                    let s = match p {
                        1 => "Manual",
                        2 => "Program AE",
                        3 => "Aperture-priority AE",
                        4 => "Shutter speed priority AE",
                        5 => "Creative",
                        6 => "Action",
                        7 => "Portrait",
                        8 => "Landscape",
                        _ => "Unknown",
                    };
                    exif.insert("ExposureProgram".to_string(), s.to_string());
                }
            }
            0x8827 | 0x8833 => {
                if let Some(iso) = read_u32_val(endian, ty, raw) {
                    exif.entry("ISO".to_string()).or_insert_with(|| iso.to_string());
                }
            }
            0x9003 => insert_ascii(exif, "DateTimeOriginal", raw),
            0x9004 => insert_ascii(exif, "CreateDate", raw),
            0x9010 => insert_ascii(exif, "OffsetTime", raw),
            0x9011 => insert_ascii(exif, "OffsetTimeOriginal", raw),
            0x9204 => {
                if let Some(ev) = read_srational(endian, raw) {
                    exif.insert("ExposureBiasValue".to_string(), format!("{ev:+.2} EV"));
                }
            }
            0x9207 => {
                if let Some(m) = read_u32_val(endian, ty, raw) {
                    let s = match m {
                        1 => "Average",
                        2 => "Center-weighted average",
                        3 => "Spot",
                        4 => "Multi-spot",
                        5 => "Multi-segment",
                        6 => "Partial",
                        _ => "Other",
                    };
                    exif.insert("MeteringMode".to_string(), s.to_string());
                }
            }
            0x9209 => {
                if let Some(fl) = read_u32_val(endian, ty, raw) {
                    let fired = (fl & 1) != 0;
                    exif.insert(
                        "Flash".to_string(),
                        if fired { "Fired" } else { "Did not fire" }.to_string(),
                    );
                }
            }
            0x920A => {
                if let Some(fl) = read_urational(endian, raw) {
                    exif.insert("FocalLength".to_string(), format!("{fl:.1} mm"));
                }
            }
            0xA001 => {
                if let Some(cs) = read_u32_val(endian, ty, raw) {
                    let s = match cs {
                        1 => "sRGB",
                        2 => "Adobe RGB",
                        0xFFFF => "Uncalibrated",
                        _ => "Other",
                    };
                    exif.insert("ColorSpace".to_string(), s.to_string());
                }
            }
            0xA002 => {
                if let Some(px) = read_u32_val(endian, ty, raw) {
                    exif.insert("PixelXDimension".to_string(), px.to_string());
                }
            }
            0xA003 => {
                if let Some(py) = read_u32_val(endian, ty, raw) {
                    exif.insert("PixelYDimension".to_string(), py.to_string());
                }
            }
            0xA403 => {
                if let Some(wb) = read_u32_val(endian, ty, raw) {
                    exif.insert(
                        "WhiteBalance".to_string(),
                        if wb == 0 { "Auto" } else { "Manual" }.to_string(),
                    );
                }
            }
            0xA405 => {
                if let Some(fl35) = read_u32_val(endian, ty, raw)
                    && fl35 > 0
                {
                    exif.insert("FocalLengthIn35mmFilm".to_string(), format!("{fl35} mm"));
                }
            }
            0xA431 => insert_ascii(exif, "BodySerialNumber", raw),
            0xA433 => insert_ascii(exif, "LensMake", raw),
            0xA434 => insert_ascii(exif, "LensModel", raw),
            _ => {
                let _ = count;
            }
        });
    }

    if let Some(off) = gps_ifd_off {
        let mut lat_ref = String::new();
        let mut lon_ref = String::new();
        let mut lat_dms: Option<[f64; 3]> = None;
        let mut lon_dms: Option<[f64; 3]> = None;
        let mut alt_ref: Option<u8> = None;
        let mut alt_val: Option<f64> = None;

        read_ifd(data, endian, off, |tag, ty, count, raw| match tag {
            1 => {
                lat_ref = clean_ascii(raw);
            }
            2 if count >= 3 => {
                lat_dms = read_dms(endian, raw);
            }
            3 => {
                lon_ref = clean_ascii(raw);
            }
            4 if count >= 3 => {
                lon_dms = read_dms(endian, raw);
            }
            5 => {
                alt_ref = raw.first().copied();
            }
            6 => {
                alt_val = read_urational(endian, raw);
            }
            29 => insert_ascii(exif, "GPSDateStamp", raw),
            _ => {
                let _ = ty;
            }
        });

        if let Some([d, m, s]) = lat_dms {
            let mut deg = d + m / 60.0 + s / 3600.0;
            let sign_ref = if lat_ref.eq_ignore_ascii_case("S") {
                deg = -deg;
                "S"
            } else {
                "N"
            };
            exif.insert(
                "GPSLatitude".to_string(),
                format!("{:.6}° ({sign_ref})", deg),
            );
        }
        if let Some([d, m, s]) = lon_dms {
            let mut deg = d + m / 60.0 + s / 3600.0;
            let sign_ref = if lon_ref.eq_ignore_ascii_case("W") {
                deg = -deg;
                "W"
            } else {
                "E"
            };
            exif.insert(
                "GPSLongitude".to_string(),
                format!("{:.6}° ({sign_ref})", deg),
            );
        }
        if let Some(alt) = alt_val {
            let signed = if alt_ref == Some(1) { -alt } else { alt };
            exif.insert("GPSAltitude".to_string(), format!("{signed:.1} m"));
        }
    }

    basic
}

fn read_ifd(
    data: &[u8],
    endian: Endian,
    offset: usize,
    mut on_entry: impl FnMut(u16, u16, u32, &[u8]),
) {
    let Some(header_end) = offset.checked_add(2) else {
        return;
    };
    if header_end > data.len() {
        return;
    }
    let count = endian.u16(&data[offset..header_end]) as usize;
    let max_entries = count.min(512);
    for idx in 0..max_entries {
        let entry_off = offset + 2 + idx * 12;
        if entry_off + 12 > data.len() {
            break;
        }
        let tag = endian.u16(&data[entry_off..entry_off + 2]);
        let ty = endian.u16(&data[entry_off + 2..entry_off + 4]);
        let num = endian.u32(&data[entry_off + 4..entry_off + 8]);
        let unit_size: usize = match ty {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => continue,
        };
        let Some(total_bytes) = (num as usize).checked_mul(unit_size) else {
            continue;
        };
        if total_bytes == 0 || total_bytes > 4 * 1024 * 1024 {
            continue;
        }
        let val_slice = if total_bytes <= 4 {
            &data[entry_off + 8..entry_off + 8 + total_bytes]
        } else {
            let val_off = endian.u32(&data[entry_off + 8..entry_off + 12]) as usize;
            let Some(end) = val_off.checked_add(total_bytes) else {
                continue;
            };
            if end > data.len() {
                continue;
            }
            &data[val_off..end]
        };
        on_entry(tag, ty, num, val_slice);
    }
}

fn read_u32_val(endian: Endian, ty: u16, raw: &[u8]) -> Option<u32> {
    match ty {
        1 if !raw.is_empty() => Some(u32::from(raw[0])),
        3 if raw.len() >= 2 => Some(u32::from(endian.u16(&raw[0..2]))),
        4 if raw.len() >= 4 => Some(endian.u32(&raw[0..4])),
        _ => None,
    }
}

fn read_u16_list(endian: Endian, ty: u16, count: u32, raw: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    let n = (count as usize).min(16);
    if ty == 3 {
        for i in 0..n {
            if i * 2 + 2 <= raw.len() {
                out.push(endian.u16(&raw[i * 2..i * 2 + 2]));
            }
        }
    } else if ty == 4 {
        for i in 0..n {
            if i * 4 + 4 <= raw.len() {
                out.push(endian.u32(&raw[i * 4..i * 4 + 4]) as u16);
            }
        }
    }
    out
}

fn read_urational_pair(endian: Endian, raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 8 {
        return None;
    }
    let num = endian.u32(&raw[0..4]);
    let den = endian.u32(&raw[4..8]);
    if den == 0 { None } else { Some((num, den)) }
}

fn read_urational(endian: Endian, raw: &[u8]) -> Option<f64> {
    let (num, den) = read_urational_pair(endian, raw)?;
    Some(num as f64 / den as f64)
}

fn read_srational(endian: Endian, raw: &[u8]) -> Option<f64> {
    if raw.len() < 8 {
        return None;
    }
    let num = endian.i32(&raw[0..4]);
    let den = endian.i32(&raw[4..8]);
    if den == 0 {
        None
    } else {
        Some(num as f64 / den as f64)
    }
}

fn read_dms(endian: Endian, raw: &[u8]) -> Option<[f64; 3]> {
    if raw.len() < 24 {
        return None;
    }
    let d = read_urational(endian, &raw[0..8])?;
    let m = read_urational(endian, &raw[8..16])?;
    let s = read_urational(endian, &raw[16..24])?;
    Some([d, m, s])
}

fn clean_ascii(raw: &[u8]) -> String {
    let trimmed = raw
        .split(|&b| b == 0)
        .next()
        .unwrap_or(raw);
    String::from_utf8_lossy(trimmed).trim().to_string()
}

fn insert_ascii(map: &mut BTreeMap<String, String>, key: &str, raw: &[u8]) {
    let val = clean_ascii(raw);
    if !val.is_empty() {
        map.insert(key.to_string(), val);
    }
}

fn format_orientation(o: u32) -> String {
    match o {
        1 => "1 (Normal)".to_string(),
        2 => "2 (Mirror horizontal)".to_string(),
        3 => "3 (Rotate 180°)".to_string(),
        4 => "4 (Mirror vertical)".to_string(),
        5 => "5 (Mirror horizontal + rotate 270° CW)".to_string(),
        6 => "6 (Rotate 90° CW)".to_string(),
        7 => "7 (Mirror horizontal + rotate 90° CW)".to_string(),
        8 => "8 (Rotate 270° CW)".to_string(),
        other => other.to_string(),
    }
}

fn format_exposure_time(num: u32, den: u32) -> String {
    if num == 0 {
        "0 s".to_string()
    } else if num < den {
        let denom = (den as f64 / num as f64).round() as u32;
        format!("1/{} s", denom.max(1))
    } else {
        let secs = num as f64 / den as f64;
        if (secs - secs.round()).abs() < 0.01 {
            format!("{:.0} s", secs)
        } else {
            format!("{secs:.2} s")
        }
    }
}

fn extract_dpi_from_exif(exif: &BTreeMap<String, String>) -> Option<(f64, f64)> {
    let x: f64 = exif.get("XResolution")?.parse().ok()?;
    let y: f64 = exif.get("YResolution")?.parse().ok()?;
    if x <= 0.0 || y <= 0.0 {
        return None;
    }
    match exif.get("ResolutionUnit").map(String::as_str) {
        Some("cm") => Some((x * 2.54, y * 2.54)),
        Some("none") => None,
        _ => Some((x, y)),
    }
}

// ---------------------------------------------------------------------------
// ICC Profile description parser (`desc` ASCII / `mluc` UTF-16BE)
// ---------------------------------------------------------------------------

fn parse_icc_profile_description(icc: &[u8]) -> Option<String> {
    if icc.len() < 132 {
        return None;
    }
    let tag_count = u32::from_be_bytes(icc[128..132].try_into().ok()?) as usize;
    let max_tags = tag_count.min(256);
    for idx in 0..max_tags {
        let off = 132 + idx * 12;
        if off + 12 > icc.len() {
            break;
        }
        let sig = &icc[off..off + 4];
        if sig != b"desc" {
            continue;
        }
        let tag_off = u32::from_be_bytes(icc[off + 4..off + 8].try_into().ok()?) as usize;
        let tag_len = u32::from_be_bytes(icc[off + 8..off + 12].try_into().ok()?) as usize;
        if tag_len < 12 || tag_off.checked_add(tag_len).is_none_or(|e| e > icc.len()) {
            continue;
        }
        let payload = &icc[tag_off..tag_off + tag_len];
        if &payload[0..4] == b"desc" && payload.len() >= 12 {
            let str_len = u32::from_be_bytes(payload[8..12].try_into().ok()?) as usize;
            let end = 12usize.saturating_add(str_len).min(payload.len());
            let s = clean_ascii(&payload[12..end]);
            if !s.is_empty() {
                return Some(s);
            }
        } else if &payload[0..4] == b"mluc" && payload.len() >= 28 {
            let rec_count = u32::from_be_bytes(payload[8..12].try_into().ok()?) as usize;
            let rec_size = u32::from_be_bytes(payload[12..16].try_into().ok()?) as usize;
            if rec_count >= 1 && rec_size >= 12 && 16 + 12 <= payload.len() {
                let s_len = u32::from_be_bytes(payload[20..24].try_into().ok()?) as usize;
                let s_off = u32::from_be_bytes(payload[24..28].try_into().ok()?) as usize;
                if s_off.checked_add(s_len).is_some_and(|e| e <= payload.len()) && s_len >= 2 {
                    let utf16: Vec<u16> = payload[s_off..s_off + s_len]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes(*c))
                        .collect();
                    let s = String::from_utf16_lossy(&utf16)
                        .trim_matches('\0')
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// IPTC-IIM parser (Photoshop APP13 8BIM resource 0x0404 & TIFF tag 33723)
// ---------------------------------------------------------------------------

fn parse_photoshop_irb(irb: &[u8], iptc: &mut BTreeMap<String, Vec<String>>) {
    let mut pos = 0usize;
    while pos + 12 <= irb.len() {
        if &irb[pos..pos + 4] != b"8BIM" {
            break;
        }
        let res_id = u16::from_be_bytes([irb[pos + 4], irb[pos + 5]]);
        pos += 6;
        // Pascal string (1-byte length + chars, padded to even total length)
        if pos >= irb.len() {
            break;
        }
        let name_len = irb[pos] as usize;
        let pascal_total = (1 + name_len + 1) & !1;
        pos = pos.saturating_add(pascal_total);
        if pos + 4 > irb.len() {
            break;
        }
        let data_len = u32::from_be_bytes(irb[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let Some(data_end) = pos.checked_add(data_len) else {
            break;
        };
        if data_end > irb.len() {
            break;
        }
        if res_id == 0x0404 {
            parse_iptc_iim(&irb[pos..data_end], iptc);
        }
        pos = data_end + (data_len & 1);
    }
}

fn parse_iptc_iim(data: &[u8], iptc: &mut BTreeMap<String, Vec<String>>) {
    let mut pos = 0usize;
    while pos + 5 <= data.len() {
        if data[pos] != 0x1C {
            pos += 1;
            continue;
        }
        let record = data[pos + 1];
        let dataset = data[pos + 2];
        let raw_len = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
        pos += 5;
        let len = if (raw_len & 0x8000) != 0 {
            let ext_bytes = raw_len & 0x7FFF;
            if ext_bytes == 0 || ext_bytes > 4 || pos + ext_bytes > data.len() {
                break;
            }
            let mut ext_len = 0usize;
            for &b in &data[pos..pos + ext_bytes] {
                ext_len = (ext_len << 8) | (b as usize);
            }
            pos += ext_bytes;
            ext_len
        } else {
            raw_len
        };
        let Some(end) = pos.checked_add(len) else {
            break;
        };
        if end > data.len() {
            break;
        }
        if record == 2
            && let Some(label) = iptc_record2_label(dataset)
        {
            let val = String::from_utf8_lossy(&data[pos..end])
                .trim_matches('\0')
                .trim()
                .to_string();
            if !val.is_empty() {
                let list = iptc.entry(label.to_string()).or_default();
                if !list.contains(&val) {
                    list.push(val);
                }
            }
        }
        pos = end;
    }
}

fn iptc_record2_label(dataset: u8) -> Option<&'static str> {
    match dataset {
        5 => Some("ObjectName (Title)"),
        7 => Some("EditStatus"),
        10 => Some("Urgency"),
        15 => Some("Category"),
        20 => Some("SupplementalCategories"),
        22 => Some("FixtureIdentifier"),
        25 => Some("Keywords"),
        26 => Some("ContentLocationCode"),
        27 => Some("ContentLocationName"),
        30 => Some("ReleaseDate"),
        35 => Some("ReleaseTime"),
        40 => Some("SpecialInstructions"),
        55 => Some("DateCreated"),
        60 => Some("TimeCreated"),
        62 => Some("DigitalCreationDate"),
        63 => Some("DigitalCreationTime"),
        65 => Some("OriginatingProgram"),
        70 => Some("ProgramVersion"),
        80 => Some("By-line (Creator)"),
        85 => Some("By-lineTitle"),
        90 => Some("City"),
        92 => Some("Sublocation"),
        95 => Some("Province-State"),
        100 => Some("CountryCode"),
        101 => Some("Country"),
        103 => Some("OriginalTransmissionReference"),
        105 => Some("Headline"),
        110 => Some("Credit"),
        115 => Some("Source"),
        116 => Some("CopyrightNotice"),
        118 => Some("Contact"),
        120 => Some("Caption-Abstract"),
        122 => Some("Writer-Editor"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// XMP parser (Dublin Core, Photoshop, IPTC Core, XMP Basic / Rights)
// ---------------------------------------------------------------------------

fn parse_xmp_xml(bytes: &[u8], xmp: &mut BTreeMap<String, Vec<String>>) {
    let Ok(xml) = std::str::from_utf8(bytes) else {
        return;
    };
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut cur_text = String::new();

    let push_val = |map: &mut BTreeMap<String, Vec<String>>, key: &str, val: &str| {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            return;
        }
        let list = map.entry(key.to_string()).or_default();
        if !list.contains(&trimmed.to_string()) {
            list.push(trimmed.to_string());
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let qname = e.name().as_ref().to_string();
                for attr in e.attributes().flatten() {
                    let k = attr.key.as_ref().to_string();
                    if is_interesting_xmp_prop(&k)
                        && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    {
                        push_val(xmp, &k, v.as_ref());
                    }
                }
                stack.push(qname);
                cur_text.clear();
            }
            Ok(Event::Empty(e)) => {
                for attr in e.attributes().flatten() {
                    let k = attr.key.as_ref().to_string();
                    if is_interesting_xmp_prop(&k)
                        && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    {
                        push_val(xmp, &k, v.as_ref());
                    }
                }
            }
            Ok(Event::Text(e)) => {
                cur_text.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(e)) => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    cur_text.push(ch);
                } else if let Some(resolved) = quick_xml::escape::resolve_predefined_entity(
                    &e.xml_content(quick_xml::XmlVersion::Implicit1_0),
                ) {
                    cur_text.push_str(resolved);
                }
            }
            Ok(Event::CData(e)) => {
                cur_text.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
            }
            Ok(Event::End(_)) => {
                if let Some(tag) = stack.pop() {
                    let trimmed = cur_text.trim();
                    if !trimmed.is_empty() {
                        if tag == "rdf:li" {
                            // Walk up past rdf:Bag / rdf:Seq / rdf:Alt to the owning property element.
                            if let Some(owner) = stack
                                .iter()
                                .rev()
                                .find(|t| !t.starts_with("rdf:"))
                                && is_interesting_xmp_prop(owner)
                            {
                                push_val(xmp, owner, trimmed);
                            }
                        } else if is_interesting_xmp_prop(&tag) {
                            push_val(xmp, &tag, trimmed);
                        }
                    }
                }
                cur_text.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

fn is_interesting_xmp_prop(qname: &str) -> bool {
    matches!(
        qname,
        "dc:title"
            | "dc:description"
            | "dc:creator"
            | "dc:subject"
            | "dc:rights"
            | "photoshop:Headline"
            | "photoshop:Credit"
            | "photoshop:Source"
            | "photoshop:City"
            | "photoshop:State"
            | "photoshop:Country"
            | "photoshop:DateCreated"
            | "photoshop:AuthorsPosition"
            | "photoshop:CaptionWriter"
            | "photoshop:Category"
            | "photoshop:Instructions"
            | "photoshop:ColorMode"
            | "photoshop:ICCProfile"
            | "Iptc4xmpCore:Location"
            | "Iptc4xmpCore:CountryCode"
            | "Iptc4xmpCore:IntellectualGenre"
            | "Iptc4xmpCore:Scene"
            | "xmp:CreatorTool"
            | "xmp:CreateDate"
            | "xmp:ModifyDate"
            | "xmp:Rating"
            | "xmp:Label"
            | "xmpRights:UsageTerms"
            | "xmpRights:WebStatement"
            | "xmpRights:Marked"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal valid JPEG containing JFIF, SOF0 with configurable sampling factors,
    /// APP1 EXIF (with Make, Model, ExposureTime, FNumber, ISO, GPS), APP1 XMP, APP2 ICC profile,
    /// and APP13 Photoshop IPTC-IIM datasets.
    fn build_synthetic_jpeg(
        width: u16,
        height: u16,
        y_sampling: u8,
        progressive: bool,
    ) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8]; // SOI

        // APP0 JFIF (300 DPI)
        let mut jfif = b"JFIF\0".to_vec();
        jfif.extend_from_slice(&[1, 1, 1]); // v1.1, units=DPI
        jfif.extend_from_slice(&300u16.to_be_bytes());
        jfif.extend_from_slice(&300u16.to_be_bytes());
        jfif.extend_from_slice(&[0, 0]);
        push_jpeg_segment(&mut out, 0xE0, &jfif);

        // APP1 EXIF (Little-Endian TIFF)
        let exif_tiff = build_synthetic_exif_tiff();
        let mut app1_exif = b"Exif\0\0".to_vec();
        app1_exif.extend_from_slice(&exif_tiff);
        push_jpeg_segment(&mut out, 0xE1, &app1_exif);

        // APP1 XMP
        let xmp_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:Credit="Agency Photo"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Sunset Harbor</rdf:li></rdf:Alt></dc:title><dc:subject><rdf:Bag><rdf:li>harbor</rdf:li><rdf:li>sunset</rdf:li></rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut app1_xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        app1_xmp.extend_from_slice(xmp_xml.as_bytes());
        push_jpeg_segment(&mut out, 0xE1, &app1_xmp);

        // APP2 ICC_PROFILE ("Display P3")
        let icc = build_synthetic_icc("Display P3");
        let mut app2 = b"ICC_PROFILE\0".to_vec();
        app2.push(1);
        app2.push(1);
        app2.extend_from_slice(&icc);
        push_jpeg_segment(&mut out, 0xE2, &app2);

        // APP13 Photoshop IRB with IPTC-IIM resource 0x0404
        let mut iptc_raw = Vec::new();
        push_iptc_dataset(&mut iptc_raw, 105, b"Fjord Launch");
        push_iptc_dataset(&mut iptc_raw, 80, b"Jane Doe");
        push_iptc_dataset(&mut iptc_raw, 25, b"norway");
        push_iptc_dataset(&mut iptc_raw, 25, b"mountains");
        push_iptc_dataset(&mut iptc_raw, 116, b"Copyright 2026 Jane Doe");

        let mut app13 = b"Photoshop 3.0\0".to_vec();
        app13.extend_from_slice(b"8BIM");
        app13.extend_from_slice(&0x0404u16.to_be_bytes());
        app13.extend_from_slice(&[0x00, 0x00]); // empty Pascal name (padded to 2 bytes)
        app13.extend_from_slice(&(iptc_raw.len() as u32).to_be_bytes());
        app13.extend_from_slice(&iptc_raw);
        if iptc_raw.len() % 2 == 1 {
            app13.push(0);
        }
        push_jpeg_segment(&mut out, 0xED, &app13);

        // SOF0 or SOF2 (3 YCbCr components)
        let mut sof = Vec::new();
        sof.push(8); // 8-bit precision
        sof.extend_from_slice(&height.to_be_bytes());
        sof.extend_from_slice(&width.to_be_bytes());
        sof.push(3);
        sof.extend_from_slice(&[1, y_sampling, 0]); // Y
        sof.extend_from_slice(&[2, 0x11, 1]); // Cb
        sof.extend_from_slice(&[3, 0x11, 1]); // Cr
        push_jpeg_segment(&mut out, if progressive { 0xC2 } else { 0xC0 }, &sof);

        out.extend_from_slice(&[0xFF, 0xD9]); // EOI
        out
    }

    fn push_jpeg_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
        out.push(0xFF);
        out.push(marker);
        let len = (payload.len() + 2) as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
    }

    fn push_iptc_dataset(out: &mut Vec<u8>, dataset: u8, val: &[u8]) {
        out.push(0x1C);
        out.push(2);
        out.push(dataset);
        out.extend_from_slice(&(val.len() as u16).to_be_bytes());
        out.extend_from_slice(val);
    }

    fn build_synthetic_icc(desc: &str) -> Vec<u8> {
        let mut icc = vec![0u8; 132 + 12];
        let tag_off = icc.len();
        let mut desc_tag = b"desc\0\0\0\0".to_vec();
        let bytes = desc.as_bytes();
        desc_tag.extend_from_slice(&((bytes.len() + 1) as u32).to_be_bytes());
        desc_tag.extend_from_slice(bytes);
        desc_tag.push(0);
        icc[128..132].copy_from_slice(&1u32.to_be_bytes());
        icc[132..136].copy_from_slice(b"desc");
        icc[136..140].copy_from_slice(&(tag_off as u32).to_be_bytes());
        icc[140..144].copy_from_slice(&(desc_tag.len() as u32).to_be_bytes());
        icc.extend_from_slice(&desc_tag);
        icc
    }

    fn build_synthetic_exif_tiff() -> Vec<u8> {
        // Header (8) + IFD0 (2 + 4*12 + 4 = 54) -> offset 62 for extra values
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());

        // Reserve IFD0 with 4 entries: Make (0x010F), Model (0x0110), Orientation (0x0112), ExifIFD (0x8769)
        let ifd0_count = 4u16;
        let ifd0_size = 2 + (ifd0_count as usize) * 12 + 4;
        buf.resize(8 + ifd0_size, 0);

        let make_off = buf.len() as u32;
        buf.extend_from_slice(b"Leica\0");
        // Model "Q3\0" is 3 bytes (<= 4), so TIFF stores it inline in the value field.
        let model_inline = u32::from_le_bytes([b'Q', b'3', 0, 0]);

        let exif_ifd_off = buf.len();
        // ExifIFD with 3 entries: ExposureTime (0x829A), FNumber (0x829D), ISO (0x8827)
        let exif_count = 3u16;
        let exif_size = 2 + (exif_count as usize) * 12 + 4;
        buf.resize(exif_ifd_off + exif_size, 0);

        let exp_off = buf.len() as u32;
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&250u32.to_le_bytes());
        let fnum_off = buf.len() as u32;
        buf.extend_from_slice(&28u32.to_le_bytes());
        buf.extend_from_slice(&10u32.to_le_bytes());

        let write_entry = |b: &mut [u8], pos: usize, tag: u16, ty: u16, count: u32, val: u32| {
            b[pos..pos + 2].copy_from_slice(&tag.to_le_bytes());
            b[pos + 2..pos + 4].copy_from_slice(&ty.to_le_bytes());
            b[pos + 4..pos + 8].copy_from_slice(&count.to_le_bytes());
            b[pos + 8..pos + 12].copy_from_slice(&val.to_le_bytes());
        };

        buf[8..10].copy_from_slice(&ifd0_count.to_le_bytes());
        write_entry(&mut buf, 10, 0x010F, 2, 6, make_off);
        write_entry(&mut buf, 22, 0x0110, 2, 3, model_inline);
        write_entry(&mut buf, 34, 0x0112, 3, 1, 6); // Rotate 90 CW
        write_entry(&mut buf, 46, 0x8769, 4, 1, exif_ifd_off as u32);

        buf[exif_ifd_off..exif_ifd_off + 2].copy_from_slice(&exif_count.to_le_bytes());
        write_entry(&mut buf, exif_ifd_off + 2, 0x829A, 5, 1, exp_off);
        write_entry(&mut buf, exif_ifd_off + 14, 0x829D, 5, 1, fnum_off);
        write_entry(&mut buf, exif_ifd_off + 26, 0x8827, 3, 1, 400);

        buf
    }

    #[test]
    fn parses_jpeg_technical_exif_iptc_xmp_and_icc_metadata() {
        let jpeg_420 = build_synthetic_jpeg(4000, 3000, 0x22, true);
        let meta = inspect_image_bytes(&jpeg_420).unwrap();

        assert_eq!(meta.technical.format, "JPEG");
        assert_eq!(meta.technical.width, 4000);
        assert_eq!(meta.technical.height, 3000);
        assert_eq!(meta.technical.aspect_ratio, "4:3 (1.33:1)");
        assert_eq!(meta.technical.bit_depth_per_channel, Some(8));
        assert_eq!(meta.technical.bits_per_pixel, Some(24));
        assert_eq!(meta.technical.chroma_subsampling.as_deref(), Some("4:2:0"));
        assert_eq!(
            meta.technical.encoding.as_deref(),
            Some("Progressive DCT (Huffman)")
        );
        assert_eq!(meta.technical.dpi_x, Some(300.0));
        assert_eq!(meta.technical.icc_profile.as_deref(), Some("Display P3"));
        assert!(meta.technical.color_space.contains("Display P3"));
        assert_eq!(
            meta.technical.orientation.as_deref(),
            Some("6 (Rotate 90° CW)")
        );

        assert_eq!(meta.exif.get("Make").map(String::as_str), Some("Leica"));
        assert_eq!(meta.exif.get("Model").map(String::as_str), Some("Q3"));
        assert_eq!(
            meta.exif.get("ExposureTime").map(String::as_str),
            Some("1/250 s")
        );
        assert_eq!(meta.exif.get("FNumber").map(String::as_str), Some("f/2.8"));
        assert_eq!(meta.exif.get("ISO").map(String::as_str), Some("400"));

        assert_eq!(
            meta.iptc.get("Headline"),
            Some(&vec!["Fjord Launch".to_string()])
        );
        assert_eq!(
            meta.iptc.get("By-line (Creator)"),
            Some(&vec!["Jane Doe".to_string()])
        );
        assert_eq!(
            meta.iptc.get("Keywords"),
            Some(&vec!["norway".to_string(), "mountains".to_string()])
        );
        assert_eq!(
            meta.iptc.get("CopyrightNotice"),
            Some(&vec!["Copyright 2026 Jane Doe".to_string()])
        );

        assert_eq!(
            meta.xmp.get("dc:title"),
            Some(&vec!["Sunset Harbor".to_string()])
        );
        assert_eq!(
            meta.xmp.get("dc:subject"),
            Some(&vec!["harbor".to_string(), "sunset".to_string()])
        );
        assert_eq!(
            meta.xmp.get("photoshop:Credit"),
            Some(&vec!["Agency Photo".to_string()])
        );

        let report = format_image_metadata("photo.jpg", &meta);
        assert!(report.contains("4:2:0"));
        assert!(report.contains("Display P3"));
        assert!(report.contains("Leica"));
        assert!(report.contains("Fjord Launch"));

        // Verify 4:2:2 and 4:4:4 detection
        let jpeg_422 = build_synthetic_jpeg(1920, 1080, 0x21, false);
        assert_eq!(
            inspect_image_bytes(&jpeg_422)
                .unwrap()
                .technical
                .chroma_subsampling
                .as_deref(),
            Some("4:2:2")
        );
        let jpeg_444 = build_synthetic_jpeg(1920, 1080, 0x11, false);
        assert_eq!(
            inspect_image_bytes(&jpeg_444)
                .unwrap()
                .technical
                .chroma_subsampling
                .as_deref(),
            Some("4:4:4")
        );
    }

    #[test]
    fn parses_png_technical_and_dpi_metadata() {
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(64, 32, image::Rgba([20, 120, 220, 200]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();

        let meta = inspect_image_bytes(&png_bytes).unwrap();
        assert_eq!(meta.technical.format, "PNG");
        assert_eq!(meta.technical.width, 64);
        assert_eq!(meta.technical.height, 32);
        assert_eq!(meta.technical.color_model, "RGBA");
        assert_eq!(meta.technical.bit_depth_per_channel, Some(8));
        assert_eq!(meta.technical.bits_per_pixel, Some(32));
        assert!(meta.technical.has_alpha);
        assert_eq!(
            meta.technical.chroma_subsampling.as_deref(),
            Some("None (RGBA)")
        );
    }

    #[test]
    fn inspects_and_decodes_real_avif_image() {
        let mut avif_bytes = Vec::new();
        let img = image::RgbaImage::from_fn(32, 24, |x, y| {
            image::Rgba([(x * 8) as u8, (y * 10) as u8, 180, if x < 16 { 128 } else { 255 }])
        });
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut avif_bytes), image::ImageFormat::Avif)
            .unwrap();

        assert_eq!(detect_image_mime(&avif_bytes), Some("image/avif"));
        assert!(is_supported_image_file(Path::new("photo.avif")));

        let meta = inspect_image_bytes(&avif_bytes).unwrap();
        assert_eq!(meta.technical.format, "AVIF");
        assert_eq!(meta.technical.mime_type, "image/avif");
        assert_eq!(meta.technical.width, 32);
        assert_eq!(meta.technical.height, 24);
        assert!(meta.technical.has_alpha);
        assert!(meta.technical.bit_depth_per_channel.is_some());
        assert!(meta.technical.chroma_subsampling.is_some());
        assert!(
            meta.technical
                .encoding
                .as_deref()
                .is_some_and(|e| e.contains("AV1"))
        );

        let decoded = decode_image_to_dynamic(&avif_bytes).unwrap();
        assert_eq!(decoded.width(), 32);
        assert_eq!(decoded.height(), 24);

        let png = transcode_image_to_png(&avif_bytes).unwrap();
        assert_eq!(detect_image_mime(&png), Some("image/png"));
        let png_meta = inspect_image_bytes(&png).unwrap();
        assert_eq!(png_meta.technical.width, 32);
        assert_eq!(png_meta.technical.height, 24);
    }

    #[test]
    fn inspects_and_decodes_jxl_bare_codestream_and_container_with_exif_and_xmp() {
        // Minimal valid JPEG XL bare codestream (from jxl-oxide spec/test vectors).
        const TINY_JXL: &[u8] = &[
            0xff, 0x0a, 0x30, 0x54, 0x10, 0x09, 0x08, 0x06, 0x01, 0x00, 0x78, 0x00, 0x4b, 0x38,
            0x41, 0x3c, 0xb6, 0x3a, 0x51, 0xfe, 0x00, 0x47, 0x1e, 0xa0, 0x85, 0xb8, 0x27, 0x1a,
            0x48, 0x45, 0x84, 0x1b, 0x71, 0x4f, 0xa8, 0x3e, 0x8e, 0x30, 0x03, 0x92, 0x84, 0x01,
        ];

        assert_eq!(detect_image_mime(TINY_JXL), Some("image/jxl"));
        assert!(is_supported_image_file(Path::new("photo.jxl")));

        let bare_meta = inspect_image_bytes(TINY_JXL).unwrap();
        assert_eq!(bare_meta.technical.format, "JPEG XL");
        assert_eq!(bare_meta.technical.mime_type, "image/jxl");
        assert!(bare_meta.technical.width > 0);
        assert!(bare_meta.technical.height > 0);
        assert!(
            bare_meta
                .technical
                .encoding
                .as_deref()
                .is_some_and(|e| e.contains("bare codestream"))
        );

        let decoded = decode_image_to_dynamic(TINY_JXL).unwrap();
        assert_eq!(decoded.width(), bare_meta.technical.width);
        assert_eq!(decoded.height(), bare_meta.technical.height);

        // Wrap codestream inside an ISOBMFF JPEG XL container with Exif and xml (XMP) boxes.
        let mut container = Vec::new();
        // JXL signature box
        container.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
        ]);
        let push_box = |out: &mut Vec<u8>, box_type: &[u8; 4], payload: &[u8]| {
            let size = (8 + payload.len()) as u32;
            out.extend_from_slice(&size.to_be_bytes());
            out.extend_from_slice(box_type);
            out.extend_from_slice(payload);
        };
        push_box(&mut container, b"ftyp", b"jxl \0\0\0\0jxl ");
        push_box(&mut container, b"jxlc", TINY_JXL);

        let mut exif_box = vec![0, 0, 0, 0]; // 4-byte TIFF header offset = 0
        exif_box.extend_from_slice(&build_synthetic_exif_tiff());
        push_box(&mut container, b"Exif", &exif_box);

        let xmp_xml = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Alpine JXL</rdf:li></rdf:Alt></dc:title></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        push_box(&mut container, b"xml ", xmp_xml);

        assert_eq!(detect_image_mime(&container), Some("image/jxl"));
        let cont_meta = inspect_image_bytes(&container).unwrap();
        assert_eq!(cont_meta.technical.format, "JPEG XL");
        assert!(
            cont_meta
                .technical
                .encoding
                .as_deref()
                .is_some_and(|e| e.contains("ISOBMFF container"))
        );
        assert_eq!(cont_meta.exif.get("Make").map(String::as_str), Some("Leica"));
        assert_eq!(cont_meta.exif.get("Model").map(String::as_str), Some("Q3"));
        assert_eq!(cont_meta.exif.get("ISO").map(String::as_str), Some("400"));
        assert_eq!(
            cont_meta.xmp.get("dc:title"),
            Some(&vec!["Alpine JXL".to_string()])
        );

        let png = transcode_image_to_png(&container).unwrap();
        assert_eq!(detect_image_mime(&png), Some("image/png"));
    }

    #[test]
    fn xmp_parser_preserves_xml_entities_and_cdata() {
        let xml = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">R&amp;D &lt;2026&gt;</rdf:li></rdf:Alt></dc:title><dc:description><rdf:Alt><rdf:li xml:lang="x-default"><![CDATA[AT&T Lab]]></rdf:li></rdf:Alt></dc:description></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut xmp = BTreeMap::new();
        parse_xmp_xml(xml, &mut xmp);
        assert_eq!(xmp.get("dc:title"), Some(&vec!["R&D <2026>".to_string()]));
        assert_eq!(xmp.get("dc:description"), Some(&vec!["AT&T Lab".to_string()]));
    }
}
