//! 画像の変換。CPU を使うので、呼び出し側で `spawn_blocking` すること。
//!
//! - 静止画: 回転情報を反映し、長辺 800px（既定）以下に縮小して、非可逆 WebP（品質 85）にする。
//!   作り直すので EXIF などのメタデータは残らない
//! - アニメーション（GIF / WebP / APNG）: 変換しない。サムネイルだけ最初のフレームから作る
//! - サムネイル: 長辺 480px の WebP
//! - アバター: 中央を正方形に切り抜き、256px の WebP

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, ImageResult, Limits,
};

pub const DEFAULT_MAX_EDGE: u32 = 800;
pub const THUMB_EDGE: u32 = 480;
pub const QUALITY: f32 = 85.0;
pub const AVATAR_EDGE: u32 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 変換する静止画。
    Still(ImageFormat),
    /// そのまま保存するアニメーション。
    Animated(ImageFormat),
    /// 画像ではない（または扱えない形式）。
    Other,
}

/// 変換した画像（WebP のバイト列）。
pub struct Encoded {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// ファイルの中身を見て、種類を判定する（拡張子や Content-Type は信用しない）。
pub fn detect(path: &Path) -> Kind {
    let format = ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .ok()
        .and_then(|r| r.format());
    let Some(format) = format else {
        return Kind::Other;
    };

    match format {
        ImageFormat::Gif | ImageFormat::WebP | ImageFormat::Png => {
            match is_animated(path, format) {
                Ok(true) => Kind::Animated(format),
                Ok(false) => Kind::Still(format),
                Err(_) => Kind::Other,
            }
        }
        ImageFormat::Jpeg | ImageFormat::Bmp | ImageFormat::Tiff => Kind::Still(format),
        _ => Kind::Other,
    }
}

fn is_animated(path: &Path, format: ImageFormat) -> ImageResult<bool> {
    let reader = BufReader::new(File::open(path)?);
    Ok(match format {
        ImageFormat::Gif => GifDecoder::new(reader)?.into_frames().take(2).count() > 1,
        ImageFormat::WebP => WebPDecoder::new(reader)?.has_animation(),
        ImageFormat::Png => PngDecoder::new(reader)?.is_apng()?,
        _ => false,
    })
}

/// 画像を読み込み、回転情報を反映する。アニメーションなら最初のフレームになる。
pub fn decode(path: &Path, format: ImageFormat) -> ImageResult<DynamicImage> {
    let reader = ImageReader::with_format(BufReader::new(File::open(path)?), format);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

pub fn convert(image: &DynamicImage, max_edge: u32) -> Result<Encoded, String> {
    let resized;
    let image = if image.width().max(image.height()) > max_edge {
        resized = image.resize(max_edge, max_edge, FilterType::Lanczos3);
        &resized
    } else {
        image
    };
    encode_webp(image)
}

pub fn thumbnail(image: &DynamicImage) -> Result<Encoded, String> {
    if image.width().max(image.height()) > THUMB_EDGE {
        encode_webp(&image.thumbnail(THUMB_EDGE, THUMB_EDGE))
    } else {
        encode_webp(image)
    }
}

/// [`thumbnail`] of an image file, upright and with its color profile. An animation gives its first frame.
/// An error for what is not an image, or takes too much memory.
pub fn thumbnail_file(path: &Path) -> Result<Encoded, String> {
    thumbnail_within(path, Limits::default().max_alloc.unwrap_or(u64::MAX))
}

const TOO_LARGE: &str = "Too large for a thumbnail";

/// [`thumbnail_file`] which holds at most `budget` bytes of the file and its pixels: a file of the share can be
/// or claim any size, and the server machine is small
fn thumbnail_within(path: &Path, budget: u64) -> Result<Encoded, String> {
    let reader = ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?;
    let format = reader.format();
    match format {
        Some(
            ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Tiff,
        ) => {}
        _ => return Err("Not an image".into()),
    }
    let jpeg = format == Some(ImageFormat::Jpeg);
    // The JPEG decoder reads the whole file before it says anything about it
    let file = if jpeg {
        std::fs::metadata(path).map_err(|e| e.to_string())?.len()
    } else {
        0
    };
    if file > budget {
        return Err(TOO_LARGE.into());
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let mut pixels = decoder.total_bytes();
    // Unless the JPEG is sequential, each of its samples is also held as a 16-bit coefficient
    if jpeg && !jpeg_is_sequential(path).unwrap_or(false) {
        pixels = pixels.saturating_mul(3);
    }
    if pixels.saturating_add(file) > budget {
        return Err(TOO_LARGE.into());
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let profile = decoder.icc_profile().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    // Shrunk before it is turned, so that the turned copy is small too
    if image.width().max(image.height()) > THUMB_EDGE {
        image = image.thumbnail(THUMB_EDGE, THUMB_EDGE);
    }
    image.apply_orientation(orientation);
    let mut thumb = encode_webp(&image)?;
    // The pixels written are RGB: a profile for CMYK or gray would distort them
    if let Some(profile) = profile.filter(|p| p.get(16..20) == Some(b"RGB ".as_slice())) {
        thumb.data = with_icc(&thumb, &profile).ok_or("Unexpected WebP from the encoder")?;
    }
    Ok(thumb)
}

/// Whether the frame header says that the JPEG is sequential (not progressive or lossless)
fn jpeg_is_sequential(path: &Path) -> io::Result<bool> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut pair = [0; 2];
    // the start of the image
    reader.read_exact(&mut pair)?;
    loop {
        reader.read_exact(&mut pair)?;
        // fill bytes may come before a marker
        while pair == [0xFF, 0xFF] {
            reader.read_exact(&mut pair[1..])?;
        }
        match pair {
            [0xFF, 0xC0 | 0xC1] => return Ok(true),
            // markers without a length
            [0xFF, 0x01 | 0xD0..=0xD8] => {}
            // another kind of frame, or the data with no frame header before it
            [
                0xFF,
                0xC2 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xD9 | 0xDA,
            ] => {
                return Ok(false);
            }
            [0xFF, _] => {
                reader.read_exact(&mut pair)?;
                reader.seek_relative(i64::from(u16::from_be_bytes(pair)) - 2)?;
            }
            _ => return Ok(false),
        }
    }
}

/// Puts a color profile into a WebP file (the extended format of the WebP container): libwebp's encoder does
/// not write one, and without it photos of a wide gamut look washed out.
fn with_icc(webp: &Encoded, profile: &[u8]) -> Option<Vec<u8>> {
    const ICC: u8 = 0x20;
    const ALPHA: u8 = 0x10;
    let chunk = |out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]| -> Option<()> {
        out.extend_from_slice(name);
        out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_le_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        Some(())
    };
    let body = webp.data.get(12..)?;
    // The header which libwebp writes only for an image with transparency, followed by the other chunks
    let (flags, rest) = match body.strip_prefix(b"VP8X") {
        Some(header) => (*header.get(4)?, header.get(14..)?),
        None => {
            // A lossless image says in its own header that it has alpha
            let alpha = body.starts_with(b"VP8L") && body.get(12)? & 0x10 != 0;
            (if alpha { ALPHA } else { 0 }, body)
        }
    };
    let mut header = vec![flags | ICC, 0, 0, 0];
    for side in [webp.width, webp.height] {
        header.extend_from_slice(&side.checked_sub(1)?.to_le_bytes()[..3]);
    }
    let mut out = b"RIFF\0\0\0\0WEBP".to_vec();
    chunk(&mut out, b"VP8X", &header)?;
    chunk(&mut out, b"ICCP", profile)?;
    out.extend_from_slice(rest);
    let size = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

/// 小さい画像は拡大しない。
pub fn avatar(image: &DynamicImage) -> Result<Encoded, String> {
    let (w, h) = (image.width(), image.height());
    if w == 0 || h == 0 {
        return Err("画像が空です".into());
    }
    let side = w.min(h);
    let square = image.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    if side > AVATAR_EDGE {
        encode_webp(&square.resize_exact(AVATAR_EDGE, AVATAR_EDGE, FilterType::Lanczos3))
    } else {
        encode_webp(&square)
    }
}

/// 非可逆 WebP にする（image クレートのエンコーダは可逆しか作れないので libwebp を使う）。
fn encode_webp(image: &DynamicImage) -> Result<Encoded, String> {
    let (width, height) = (image.width(), image.height());
    let encoded = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        webp::Encoder::from_rgba(&rgba, width, height).encode_simple(false, QUALITY)
    } else {
        let rgb = image.to_rgb8();
        webp::Encoder::from_rgb(&rgb, width, height).encode_simple(false, QUALITY)
    }
    .map_err(|e| format!("WebP にできませんでした（{width}x{height}）: {e:?}"))?;
    Ok(Encoded {
        data: encoded.to_vec(),
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::codecs::png::PngEncoder;
    use image::{ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};

    use super::*;

    /// Enough of an ICC profile to be told apart: its color space is at bytes 16 to 20
    fn profile(space: &[u8; 4]) -> Vec<u8> {
        let mut profile = vec![7; 131];
        profile[16..20].copy_from_slice(space);
        profile
    }

    /// Red on the left half, blue on the right
    fn halves(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgb([230, 20, 20])
            } else {
                Rgb([20, 20, 230])
            }
        })
    }

    fn made(data: &[u8]) -> Result<Encoded, String> {
        within(data, u64::MAX)
    }

    fn within(data: &[u8], budget: u64) -> Result<Encoded, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        std::fs::write(&path, data).unwrap();
        thumbnail_within(&path, budget)
    }

    fn png(image: &DynamicImage, icc: Option<Vec<u8>>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = PngEncoder::new(&mut out);
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc).unwrap();
        }
        image.write_with_encoder(encoder).unwrap();
        out
    }

    fn read(thumb: &Encoded) -> (DynamicImage, Option<Vec<u8>>) {
        let mut decoder = WebPDecoder::new(Cursor::new(&thumb.data)).unwrap();
        let icc = decoder.icc_profile().unwrap();
        (DynamicImage::from_decoder(decoder).unwrap(), icc)
    }

    #[test]
    fn every_format_gives_a_thumbnail_that_fits() {
        for format in [
            ImageFormat::Jpeg,
            ImageFormat::Png,
            ImageFormat::Gif,
            ImageFormat::WebP,
            ImageFormat::Bmp,
            ImageFormat::Tiff,
        ] {
            let mut data = Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(halves(960, 480))
                .write_to(&mut data, format)
                .unwrap();
            let (image, _) = read(&made(data.get_ref()).unwrap());
            assert_eq!((image.width(), image.height()), (480, 240), "{format:?}");
            assert!(image.to_rgb8()[(10, 10)][0] > 150, "{format:?}");
        }
    }

    #[test]
    fn an_animation_gives_its_first_frame() {
        let mut data = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut data);
            for color in [[250, 0, 0, 255], [0, 0, 250, 255]] {
                let frame = RgbaImage::from_pixel(20, 10, Rgba(color));
                encoder.encode_frame(image::Frame::new(frame)).unwrap();
            }
        }
        let (image, _) = read(&made(&data).unwrap());
        assert_eq!((image.width(), image.height()), (20, 10));
        assert!(image.to_rgb8()[(5, 5)][0] > 200);
    }

    #[test]
    fn the_color_profile_stays_with_the_pixels() {
        let opaque = DynamicImage::ImageRgb8(halves(600, 300));
        let (image, icc) = read(&made(&png(&opaque, Some(profile(b"RGB ")))).unwrap());
        assert_eq!(icc, Some(profile(b"RGB ")));
        assert_eq!((image.width(), image.height()), (480, 240));
        assert!(image.to_rgb8()[(10, 10)][0] > 150);

        // with transparency, which libwebp writes in the extended format itself
        let clear = DynamicImage::ImageRgba8(RgbaImage::from_fn(40, 20, |x, _| {
            if x < 20 {
                Rgba([0, 0, 0, 0])
            } else {
                Rgba([9, 99, 9, 255])
            }
        }));
        let (image, icc) = read(&made(&png(&clear, Some(profile(b"RGB ")))).unwrap());
        assert_eq!(icc, Some(profile(b"RGB ")));
        assert_eq!((image.width(), image.height()), (40, 20));
        let pixels = image.to_rgba8();
        assert_eq!((pixels[(5, 5)][3], pixels[(30, 5)][3]), (0, 255));

        let (_, icc) = read(&made(&png(&opaque, Some(profile(b"CMYK")))).unwrap());
        assert_eq!(icc, None);
        let (_, icc) = read(&made(&png(&opaque, None)).unwrap());
        assert_eq!(icc, None);
    }

    /// A JPEG that says it is to be turned a quarter clockwise (EXIF orientation 6), as a phone held upright writes
    #[test]
    fn a_photo_is_turned_as_its_exif_says() {
        let mut data = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(halves(400, 200))
            .write_to(&mut data, ImageFormat::Jpeg)
            .unwrap();
        let mut jpeg = data.into_inner();
        let exif: &[u8] =
            b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut segment = vec![0xFF, 0xE1];
        segment.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
        segment.extend_from_slice(exif);
        jpeg.splice(2..2, segment);
        let (image, _) = read(&made(&jpeg).unwrap());
        assert_eq!((image.width(), image.height()), (200, 400));
        // what was on the left is now on top
        let pixels = image.to_rgb8();
        assert!(pixels[(100, 20)][0] > 150 && pixels[(100, 380)][2] > 150);
    }

    #[test]
    fn a_jpeg_counts_its_file_and_its_coefficients() {
        let mut data = Cursor::new(Vec::new());
        // 60,000 bytes of pixels in a file of a few thousand
        DynamicImage::ImageRgb8(halves(200, 100))
            .write_to(&mut data, ImageFormat::Jpeg)
            .unwrap();
        let mut jpeg = data.into_inner();
        assert!(within(&jpeg, 100_000).is_ok());
        assert_eq!(within(&jpeg, 60_000).err().as_deref(), Some(TOO_LARGE));
        assert_eq!(within(&jpeg, 100).err().as_deref(), Some(TOO_LARGE));
        // the same headers, said to be of a progressive one
        let frame = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        jpeg[frame + 1] = 0xC2;
        assert_eq!(within(&jpeg, 100_000).err().as_deref(), Some(TOO_LARGE));
    }

    #[test]
    fn what_is_not_an_image_or_too_large_is_refused() {
        assert!(made(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_err());
        assert!(made(b"hello").is_err());
        // the header of a 40000 x 40000 BMP: 4.8 GB of pixels
        let mut bmp = b"BM".to_vec();
        for part in [54u32, 0, 54, 40, 40_000, 40_000] {
            bmp.extend_from_slice(&part.to_le_bytes());
        }
        bmp.extend_from_slice(&[1, 0, 24, 0]);
        bmp.extend_from_slice(&[0; 24]);
        assert!(made(&bmp).is_err());
    }
}
