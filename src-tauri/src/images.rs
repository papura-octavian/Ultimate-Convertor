use crate::{formats, media};
use image::{
    codecs::{gif::GifEncoder, jpeg::JpegDecoder, png::PngEncoder},
    imageops::FilterType,
    metadata::Orientation,
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, RgbImage,
};
use fast_image_resize::{ResizeAlg, ResizeOptions, Resizer};
use std::{
    fs::File,
    io::{BufWriter, Cursor, Write},
    path::Path,
};

/// A decoded image, upright, with its RGB color profile when it has one.
pub struct Loaded {
    pub img: DynamicImage,
    pub icc: Option<Vec<u8>>,
}

/// Decodes any supported still image (EXIF orientation applied).
pub fn load(path: &Path) -> Result<Loaded, String> {
    let ext = formats::ext_of(path);
    if formats::IMAGE_FFMPEG.contains(&ext.as_str()) {
        return load_with_ffmpeg(path);
    }
    // Odd files (CMYK JPEGs, exotic TIFFs) the image crate rejects still open through ffmpeg.
    load_native(path).or_else(|native_err| load_with_ffmpeg(path).map_err(|_| native_err))
}

fn decode(mut decoder: impl ImageDecoder) -> Result<Loaded, String> {
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    // Everything is converted to RGB, so a gray or CMYK profile no longer describes the pixels.
    let icc = decoder.icc_profile().ok().flatten().filter(|p| p.get(16..20) == Some(b"RGB "));
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    Ok(Loaded { img, icc })
}

fn load_native(path: &Path) -> Result<Loaded, String> {
    let mut reader = ImageReader::open(path).map_err(|e| e.to_string())?.with_guessed_format().map_err(|e| e.to_string())?;
    reader.no_limits();
    decode(reader.into_decoder().map_err(|e| e.to_string())?)
}

fn load_with_ffmpeg(path: &Path) -> Result<Loaded, String> {
    let png = media::decode_still(path)?;
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    reader.no_limits();
    decode(reader.into_decoder().map_err(|e| e.to_string())?)
}

/// The file's own bytes when it is a plain upright RGB or gray JPEG that a PDF can embed untouched.
pub fn jpeg_passthrough(path: &Path, max_side: u32) -> Option<(Vec<u8>, u32, u32, bool)> {
    let bytes = std::fs::read(path).ok()?;
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut decoder = JpegDecoder::new(Cursor::new(&bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    let gray = match decoder.original_color_type() {
        ExtendedColorType::L8 => true,
        ExtendedColorType::Rgb8 => false,
        _ => return None,
    };
    let fits = max_side == 0 || w.max(h) <= max_side;
    let upright = matches!(decoder.orientation(), Ok(Orientation::NoTransforms));
    drop(decoder);
    (fits && upright).then_some((bytes, w, h, gray))
}

/// Shrinks so the longest side is at most `max_side`; never enlarges.
pub fn fit(img: DynamicImage, max_side: u32) -> DynamicImage {
    if max_side == 0 || (img.width() <= max_side && img.height() <= max_side) {
        return img;
    }
    let scale = max_side as f64 / img.width().max(img.height()) as f64;
    let side = |v: u32| ((v as f64 * scale).round() as u32).clamp(1, max_side);
    let (w, h) = (side(img.width()), side(img.height()));
    // SIMD resize; the plain one stays as a fallback for pixel types it doesn't take.
    let mut out = DynamicImage::new(w, h, img.color());
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(fast_image_resize::FilterType::CatmullRom));
    match Resizer::new().resize(&img, &mut out, &options) {
        Ok(()) => out,
        Err(_) => img.resize_exact(w, h, FilterType::CatmullRom),
    }
}

/// Encodes a JPEG, keeping the color profile so wide-gamut photos don't change color.
pub fn write_jpeg(w: impl Write, rgb: &RgbImage, quality: u8, icc: Option<&[u8]>) -> Result<(), String> {
    let (Ok(wd), Ok(ht)) = (u16::try_from(rgb.width()), u16::try_from(rgb.height())) else {
        return Err("JPEG is limited to 65535 px per side; set a max size".into());
    };
    let mut enc = jpeg_encoder::Encoder::new(w, quality.clamp(1, 100));
    if let Some(icc) = icc {
        enc.add_icc_profile(icc).map_err(|e| e.to_string())?;
    }
    enc.encode(rgb, wd, ht, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())
}

/// RGB with any transparency composited onto white (for JPEG and PDF).
pub fn flatten_rgb(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity(w as usize * h as usize * 3);
    for p in rgba.as_raw().chunks_exact(4) {
        let a = p[3] as u32;
        let mix = |c: u8| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
        out.extend_from_slice(&[mix(p[0]), mix(p[1]), mix(p[2])]);
    }
    RgbImage::from_raw(w, h, out).expect("buffer matches the size")
}

/// 8 bits per channel, keeping alpha only when the image has it.
fn to_8bit(img: DynamicImage) -> DynamicImage {
    match img {
        DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) | DynamicImage::ImageLuma8(_) | DynamicImage::ImageLumaA8(_) => img,
        _ if img.color().has_alpha() => DynamicImage::ImageRgba8(img.to_rgba8()),
        _ => DynamicImage::ImageRgb8(img.to_rgb8()),
    }
}

pub fn save(image: Loaded, target: &str, quality: u8, out: &Path) -> Result<(), String> {
    let Loaded { img, icc } = image;
    let q = quality.clamp(1, 100);
    let file = File::create(out).map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(file);
    let err = |e: image::ImageError| e.to_string();
    match target {
        "jpg" => write_jpeg(&mut w, &flatten_rgb(img), q, icc.as_deref())?,
        "webp" => {
            let img = to_8bit(img);
            let (wd, ht) = (img.width(), img.height());
            if wd > 16383 || ht > 16383 {
                return Err("WebP is limited to 16383 px per side; set a max size".into());
            }
            let mem = if img.color().has_alpha() {
                let rgba = img.into_rgba8();
                let enc = webp::Encoder::from_rgba(&rgba, wd, ht);
                if q >= 100 { enc.encode_lossless() } else { enc.encode(q as f32) }
            } else {
                let rgb = img.into_rgb8();
                let enc = webp::Encoder::from_rgb(&rgb, wd, ht);
                if q >= 100 { enc.encode_lossless() } else { enc.encode(q as f32) }
            };
            w.write_all(&mem).map_err(|e| e.to_string())?;
        }
        "gif" => {
            let rgba = img.into_rgba8();
            GifEncoder::new_with_speed(&mut w, 10)
                .encode(rgba.as_raw(), rgba.width(), rgba.height(), ExtendedColorType::Rgba8)
                .map_err(err)?;
        }
        "png" | "tiff" => {
            // Both keep 16-bit depth; float images (HDR, EXR) go down to 8 bits.
            let img = match img {
                DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_) => to_8bit(img),
                other => other,
            };
            if target == "png" {
                let mut enc = PngEncoder::new(&mut w);
                if let Some(icc) = icc {
                    let _ = enc.set_icc_profile(icc);
                }
                img.write_with_encoder(enc).map_err(err)?;
            } else {
                img.write_to(&mut w, ImageFormat::Tiff).map_err(err)?;
            }
        }
        "ico" => to_8bit(fit(img, 256)).write_to(&mut w, ImageFormat::Ico).map_err(err)?,
        "bmp" => to_8bit(img).write_to(&mut w, ImageFormat::Bmp).map_err(err)?,
        "tga" => to_8bit(img).write_to(&mut w, ImageFormat::Tga).map_err(err)?,
        "qoi" => {
            let img = if img.color().has_alpha() { DynamicImage::ImageRgba8(img.into_rgba8()) } else { DynamicImage::ImageRgb8(img.into_rgb8()) };
            img.write_to(&mut w, ImageFormat::Qoi).map_err(err)?
        }
        other => return Err(format!("Unsupported image target: {other}")),
    }
    w.flush().map_err(|e| e.to_string())
}

/// A small JPEG preview for the file list.
pub fn thumbnail_jpeg(path: &Path) -> Result<Vec<u8>, String> {
    let Loaded { img, icc } = load(path)?;
    let mut out = Vec::new();
    write_jpeg(&mut out, &flatten_rgb(img.thumbnail(144, 144)), 78, icc.as_deref())?;
    Ok(out)
}
