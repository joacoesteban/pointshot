use crate::tree::Frame;
use anyhow::{Context as _, ensure};
use image::RgbaImage;
use image::imageops::{self, FilterType};
use png::{BitDepth, ColorType, Compression, Filter, PixelDimensions, Unit};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tauri::http::{Method, Request, Response, StatusCode, header};

// A point is 1/72 inch, and pHYs counts pixels per metre.
const PIXELS_PER_METER_AT_1X: f64 = 72.0 * 39.370_078_74;

#[derive(Clone, Debug)]
pub struct CapturedImage {
    pub image: RgbaImage,
    pub scale: Option<f64>,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct DisplaySlice {
    pub frame: Frame,
    pub scale: f64,
    pub image: RgbaImage,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureRequest {
    pub frame: Frame,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub window_id: Option<u32>,
}

pub fn encode_png(
    image: &RgbaImage,
    scale: f64,
    icc_profile: Option<&[u8]>,
) -> anyhow::Result<Vec<u8>> {
    let ppu = (PIXELS_PER_METER_AT_1X * scale.max(1.0)).round() as u32;
    let mut info = png::Info::with_size(image.width(), image.height());
    info.pixel_dims = Some(PixelDimensions {
        xppu: ppu,
        yppu: ppu,
        unit: Unit::Meter,
    });
    info.icc_profile = icc_profile
        .filter(|profile| !profile.is_empty())
        .map(Cow::Borrowed);
    encode(image, info, Compression::Balanced, Filter::Adaptive)
}

pub fn encode_fast_png(image: &RgbaImage, icc_profile: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
    let mut info = png::Info::with_size(image.width(), image.height());
    info.icc_profile = icc_profile
        .filter(|profile| !profile.is_empty())
        .map(Cow::Borrowed);
    encode(image, info, Compression::Fast, Filter::Sub)
}

fn encode(
    image: &RgbaImage,
    mut info: png::Info<'_>,
    compression: Compression,
    filter: Filter,
) -> anyhow::Result<Vec<u8>> {
    info.color_type = ColorType::Rgba;
    info.bit_depth = BitDepth::Eight;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::with_info(&mut bytes, info)?;
    encoder.set_compression(compression);
    encoder.set_filter(filter);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(image.as_raw())?;
    writer.finish()?;
    Ok(bytes)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn png_dimensions_and_scale(png_bytes: &[u8]) -> anyhow::Result<(u32, u32, f64)> {
    let reader = png::Decoder::new(Cursor::new(png_bytes))
        .read_info()
        .context("reading the PNG header")?;
    let info = reader.info();
    let scale = match info.pixel_dims {
        Some(PixelDimensions {
            xppu,
            unit: Unit::Meter,
            ..
        }) if xppu > 0 => {
            let raw = f64::from(xppu) / PIXELS_PER_METER_AT_1X;
            // Below 1.25 the density is a 1x export at some other DPI, not a HiDPI display.
            match raw >= 1.25 {
                true => (raw * 4.0).round() / 4.0,
                false => 1.0,
            }
        }
        _ => 1.0,
    };
    Ok((info.width, info.height, scale))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn unpack_pixels(
    raw: &[u8],
    width: u32,
    height: u32,
    bytes_per_row: usize,
    bgr: bool,
    premultiplied: bool,
    opaque: bool,
) -> anyhow::Result<RgbaImage> {
    let row_bytes = width as usize * 4;
    ensure!(
        bytes_per_row >= row_bytes,
        "a row of {bytes_per_row} bytes cannot hold {width} pixels"
    );
    ensure!(
        raw.len() >= bytes_per_row * height as usize,
        "{} bytes cannot hold {height} rows of {bytes_per_row}",
        raw.len()
    );
    let unpremultiply = |channel: u8, alpha: u8| {
        ((u32::from(channel) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8
    };
    let pixels = raw
        .chunks_exact(bytes_per_row.max(1))
        .take(height as usize)
        .flat_map(|row| row[..row_bytes].as_chunks::<4>().0)
        .flat_map(|&[c0, c1, c2, c3]| {
            let (r, g, b) = match bgr {
                true => (c2, c1, c0),
                false => (c0, c1, c2),
            };
            match (opaque, premultiplied, c3) {
                (true, _, _) => [r, g, b, 255],
                (false, true, 0) => [0, 0, 0, 0],
                (false, true, a) if a < 255 => [
                    unpremultiply(r, a),
                    unpremultiply(g, a),
                    unpremultiply(b, a),
                    a,
                ],
                (false, _, a) => [r, g, b, a],
            }
        })
        .collect();
    RgbaImage::from_raw(width, height, pixels).context("assembling the unpacked pixels")
}

pub fn intersect(a: Frame, b: Frame) -> Option<Frame> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let width = (a.x + a.width).min(b.x + b.width) - x;
    let height = (a.y + a.height).min(b.y + b.height) - y;
    (width > 0.0 && height > 0.0).then_some(Frame {
        x,
        y,
        width,
        height,
    })
}

fn source_rect(slice: &DisplaySlice, inter: Frame, coord_is_points: bool) -> (u32, u32, u32, u32) {
    let factor = match coord_is_points {
        true => slice.scale,
        false => 1.0,
    };
    let (width, height) = slice.image.dimensions();
    let sx = ((inter.x - slice.frame.x) * factor)
        .round()
        .clamp(0.0, f64::from(width)) as u32;
    let sy = ((inter.y - slice.frame.y) * factor)
        .round()
        .clamp(0.0, f64::from(height)) as u32;
    let sw = ((inter.width * factor).round().max(1.0) as u32).min(width.saturating_sub(sx));
    let sh = ((inter.height * factor).round().max(1.0) as u32).min(height.saturating_sub(sy));
    (sx, sy, sw, sh)
}

pub fn composite_slices(
    target: Frame,
    slices: &[DisplaySlice],
    coord_is_points: bool,
) -> anyhow::Result<CapturedImage> {
    let hits: Vec<(&DisplaySlice, Frame)> = slices
        .iter()
        .filter_map(|slice| intersect(target, slice.frame).map(|inter| (slice, inter)))
        .collect();
    ensure!(
        !hits.is_empty(),
        "capture region does not intersect any display"
    );
    let known_scale = hits
        .iter()
        .map(|(slice, _)| slice.scale)
        .filter(|&scale| scale > 0.0)
        .fold(0.0, f64::max);
    let target_scale = match known_scale > 0.0 {
        true => Some(known_scale.max(1.0)),
        false => None,
    };
    let out_factor = match coord_is_points {
        true => target_scale.unwrap_or(1.0),
        false => 1.0,
    };
    let out_w = (target.width * out_factor).round().max(1.0) as u32;
    let out_h = (target.height * out_factor).round().max(1.0) as u32;
    let icc_profile = hits
        .iter()
        .filter_map(|(slice, inter)| {
            slice
                .icc_profile
                .as_ref()
                .map(|icc| (inter.width * inter.height, icc))
        })
        .max_by(|(a, _), (b, _)| a.total_cmp(b))
        .map(|(_, icc)| icc.clone());

    if let [(slice, inter)] = hits.as_slice()
        && *inter == target
    {
        let (sx, sy, sw, sh) = source_rect(slice, *inter, coord_is_points);
        if (sw, sh) == (out_w, out_h) {
            return Ok(CapturedImage {
                image: imageops::crop_imm(&slice.image, sx, sy, sw, sh).to_image(),
                scale: target_scale,
                icc_profile,
            });
        }
    }

    let mut canvas = RgbaImage::new(out_w, out_h);
    for (slice, inter) in &hits {
        let (sx, sy, sw, sh) = source_rect(slice, *inter, coord_is_points);
        let dx = ((inter.x - target.x) * out_factor)
            .round()
            .clamp(0.0, f64::from(out_w)) as u32;
        let dy = ((inter.y - target.y) * out_factor)
            .round()
            .clamp(0.0, f64::from(out_h)) as u32;
        let dw = ((inter.width * out_factor).round().max(1.0) as u32).min(out_w.saturating_sub(dx));
        let dh =
            ((inter.height * out_factor).round().max(1.0) as u32).min(out_h.saturating_sub(dy));
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
            continue;
        }
        let piece = imageops::crop_imm(&slice.image, sx, sy, sw, sh).to_image();
        let piece = match (sw, sh) == (dw, dh) {
            true => piece,
            false => imageops::resize(&piece, dw, dh, FilterType::Lanczos3),
        };
        imageops::replace(&mut canvas, &piece, i64::from(dx), i64::from(dy));
    }
    Ok(CapturedImage {
        image: canvas,
        scale: target_scale,
        icc_profile,
    })
}

struct FrozenSession {
    generation: u64,
    slices: Arc<[DisplaySlice]>,
    screens: HashMap<String, Frame>,
    backdrops: HashMap<String, Vec<u8>>,
    coord_is_points: bool,
}

#[derive(Default)]
struct FreezeState {
    generation: u64,
    session: Option<FrozenSession>,
}

#[derive(Default)]
pub struct FreezeBuffer {
    state: Mutex<FreezeState>,
}

impl FreezeBuffer {
    fn state(&self) -> MutexGuard<'_, FreezeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(
        &self,
        slices: Vec<DisplaySlice>,
        screens: HashMap<String, Frame>,
        coord_is_points: bool,
    ) {
        let mut state = self.state();
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.session = Some(FrozenSession {
            generation,
            slices: Arc::from(slices),
            screens,
            backdrops: HashMap::new(),
            coord_is_points,
        });
    }

    pub fn clear(&self) {
        self.state().session = None;
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.state().session.is_some()
    }

    pub fn crop(&self, frame: Frame) -> Option<anyhow::Result<CapturedImage>> {
        let (slices, coord_is_points) = {
            let state = self.state();
            let session = state.session.as_ref()?;
            (Arc::clone(&session.slices), session.coord_is_points)
        };
        Some(composite_slices(frame, &slices, coord_is_points))
    }

    // Encode outside the lock so multi-monitor backdrops run in parallel and never stall crop or clear.
    pub fn backdrop(&self, label: &str) -> Option<Vec<u8>> {
        let (generation, slices, screen, coord_is_points) = {
            let state = self.state();
            let session = state.session.as_ref()?;
            if let Some(cached) = session.backdrops.get(label) {
                return Some(cached.clone());
            }
            (
                session.generation,
                Arc::clone(&session.slices),
                *session.screens.get(label)?,
                session.coord_is_points,
            )
        };
        let cropped = composite_slices(screen, &slices, coord_is_points).ok()?;
        let png = encode_fast_png(&cropped.image, cropped.icc_profile.as_deref()).ok()?;
        if let Some(session) = self.state().session.as_mut()
            && session.generation == generation
        {
            session.backdrops.insert(label.to_string(), png.clone());
        }
        Some(png)
    }

    // Answers only `/freeze/<label>`, so the caller can hand every other path to the shot store.
    pub fn protocol_response(&self, request: &Request<Vec<u8>>) -> Option<Response<Vec<u8>>> {
        let label = request
            .uri()
            .path()
            .strip_prefix("/freeze/")?
            .trim_end_matches('/');
        let response = Response::builder().header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        let built = match *request.method() {
            Method::OPTIONS => response
                .status(StatusCode::NO_CONTENT)
                .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS")
                .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
                .body(Vec::new()),
            _ => match self.backdrop(label) {
                Some(bytes) => response
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/png")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(bytes),
                None => response.status(StatusCode::NOT_FOUND).body(Vec::new()),
            },
        };
        Some(built.unwrap_or_else(|_| {
            let mut fallback = Response::new(Vec::new());
            *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            fallback
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
    const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);

    fn frame(x: f64, y: f64, width: f64, height: f64) -> Frame {
        Frame {
            x,
            y,
            width,
            height,
        }
    }

    fn slice(frame: Frame, scale: f64, color: Rgba<u8>, icc: Option<&[u8]>) -> DisplaySlice {
        DisplaySlice {
            frame,
            scale,
            image: RgbaImage::from_pixel(
                (frame.width * scale) as u32,
                (frame.height * scale) as u32,
                color,
            ),
            icc_profile: icc.map(<[u8]>::to_vec),
        }
    }

    fn gradient(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| Rgba([x as u8, y as u8, 7, 255]))
    }

    #[test]
    fn encodes_density_and_reads_it_back() {
        let image = gradient(4, 3);
        for (scale, ppu, expected) in [
            (1.0, 2835, 1.0),
            (0.5, 2835, 1.0),
            (1.5, 4252, 1.5),
            (2.0, 5669, 2.0),
            (3.0, 8504, 3.0),
        ] {
            let bytes = encode_png(&image, scale, None).unwrap();
            let reader = png::Decoder::new(Cursor::new(&bytes)).read_info().unwrap();
            let Some(PixelDimensions { xppu, yppu, unit }) = reader.info().pixel_dims else {
                panic!("no pHYs chunk at {scale}x");
            };
            assert_eq!((xppu, yppu, unit), (ppu, ppu, Unit::Meter));
            assert_eq!(png_dimensions_and_scale(&bytes).unwrap(), (4, 3, expected));
        }
    }

    #[test]
    fn keeps_the_icc_profile_and_the_pixels() {
        let image = gradient(5, 2);
        let profile = b"not really an ICC profile, but bytes all the same".to_vec();
        let bytes = encode_png(&image, 2.0, Some(&profile)).unwrap();
        let mut reader = png::Decoder::new(Cursor::new(&bytes)).read_info().unwrap();
        assert_eq!(
            reader.info().icc_profile.as_deref(),
            Some(profile.as_slice())
        );
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels, image.into_raw());

        let without = encode_png(&gradient(1, 1), 1.0, Some(&[])).unwrap();
        let reader = png::Decoder::new(Cursor::new(&without))
            .read_info()
            .unwrap();
        assert!(reader.info().icc_profile.is_none());
    }

    #[test]
    fn fast_png_decodes_to_the_same_pixels() {
        let image = gradient(9, 6);
        let bytes = encode_fast_png(&image, Some(b"p3")).unwrap();
        let reader = png::Decoder::new(Cursor::new(&bytes)).read_info().unwrap();
        assert_eq!(reader.info().icc_profile.as_deref(), Some(&b"p3"[..]));
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded, image);
        assert_eq!(png_dimensions_and_scale(&bytes).unwrap(), (9, 6, 1.0));
    }

    #[test]
    fn unpremultiplies_bgra() {
        // 128 alpha holding half-intensity blue 64 and red 32: 64 * 255 / 128 rounds to 128, 32 to 64.
        let raw = [64, 0, 32, 128, 10, 20, 30, 0, 1, 2, 3, 255];
        let image = unpack_pixels(&raw, 3, 1, 12, true, true, false).unwrap();
        assert_eq!(
            image.into_raw(),
            [64, 0, 128, 128, 0, 0, 0, 0, 3, 2, 1, 255]
        );
    }

    #[test]
    fn treats_bgrx_as_opaque_and_skips_row_padding() {
        let raw = [
            1, 2, 3, 0, 4, 5, 6, 9, 0xAA, 0xAA, 0xAA, 0xAA, //
            7, 8, 9, 0, 10, 11, 12, 9, 0xAA, 0xAA, 0xAA, 0xAA,
        ];
        let image = unpack_pixels(&raw, 2, 2, 12, true, true, true).unwrap();
        assert_eq!(
            image.into_raw(),
            [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]
        );
        let rgba = unpack_pixels(&[1, 2, 3, 40], 1, 1, 4, false, false, false).unwrap();
        assert_eq!(rgba.into_raw(), [1, 2, 3, 40]);
    }

    #[test]
    fn rejects_short_buffers() {
        assert!(unpack_pixels(&[0; 16], 2, 2, 4, false, false, false).is_err());
        assert!(unpack_pixels(&[0; 12], 2, 2, 8, false, false, false).is_err());
    }

    #[test]
    fn intersects_overlapping_frames_only() {
        assert_eq!(
            intersect(frame(0., 0., 10., 10.), frame(5., -5., 10., 10.)),
            Some(frame(5., 0., 5., 5.))
        );
        assert_eq!(
            intersect(frame(0., 0., 10., 10.), frame(10., 0., 10., 10.)),
            None
        );
    }

    #[test]
    fn crops_inside_one_display() {
        let display = DisplaySlice {
            frame: frame(0., 0., 100., 50.),
            scale: 2.0,
            image: gradient(200, 100),
            icc_profile: Some(b"p3".to_vec()),
        };
        let captured = composite_slices(
            frame(10., 5., 20., 10.),
            std::slice::from_ref(&display),
            true,
        )
        .unwrap();
        assert_eq!(captured.image.dimensions(), (40, 20));
        assert_eq!(captured.image.get_pixel(0, 0), &Rgba([20, 10, 7, 255]));
        assert_eq!(captured.scale, Some(2.0));
        assert_eq!(captured.icc_profile.as_deref(), Some(&b"p3"[..]));

        let physical = composite_slices(frame(10., 5., 20., 10.), &[display], false).unwrap();
        assert_eq!(physical.image.dimensions(), (20, 10));
        assert_eq!(physical.image.get_pixel(0, 0), &Rgba([10, 5, 7, 255]));

        let unknown_scale = composite_slices(
            frame(0., 0., 5., 5.),
            &[slice(frame(0., 0., 10., 10.), 0.0, RED, None)],
            false,
        )
        .unwrap();
        assert_eq!(unknown_scale.scale, None);
    }

    #[test]
    fn spans_two_displays_side_by_side() {
        let slices = [
            slice(frame(0., 0., 100., 100.), 1.0, RED, None),
            slice(frame(100., 0., 100., 100.), 1.0, BLUE, None),
        ];
        let captured = composite_slices(frame(90., 10., 20., 10.), &slices, false).unwrap();
        assert_eq!(captured.image.dimensions(), (20, 10));
        assert_eq!(captured.image.get_pixel(9, 5), &RED);
        assert_eq!(captured.image.get_pixel(10, 5), &BLUE);
    }

    #[test]
    fn spans_a_display_left_of_the_main_one() {
        let slices = [
            slice(frame(-50., -20., 50., 40.), 1.0, BLUE, None),
            slice(frame(0., 0., 100., 100.), 1.0, RED, None),
        ];
        let captured = composite_slices(frame(-10., -10., 20., 20.), &slices, false).unwrap();
        assert_eq!(captured.image.dimensions(), (20, 20));
        assert_eq!(captured.image.get_pixel(0, 0), &BLUE);
        assert_eq!(captured.image.get_pixel(9, 19), &BLUE);
        assert_eq!(captured.image.get_pixel(10, 15), &RED);
        assert_eq!(captured.image.get_pixel(15, 5), &Rgba([0, 0, 0, 0]));
    }

    #[test]
    fn upscales_the_1x_display_to_the_retina_one() {
        let slices = [
            slice(frame(0., 0., 100., 100.), 2.0, RED, None),
            slice(frame(100., 0., 100., 100.), 1.0, BLUE, None),
        ];
        let captured = composite_slices(frame(80., 0., 40., 10.), &slices, true).unwrap();
        assert_eq!(captured.scale, Some(2.0));
        assert_eq!(captured.image.dimensions(), (80, 20));
        assert_eq!(captured.image.get_pixel(39, 10), &RED);
        assert_eq!(captured.image.get_pixel(40, 10), &BLUE);
        assert_eq!(captured.image.get_pixel(79, 19), &BLUE);
    }

    #[test]
    fn takes_the_profile_of_the_largest_overlap() {
        let slices = [
            slice(frame(0., 0., 100., 100.), 1.0, RED, Some(b"small")),
            slice(frame(100., 0., 100., 100.), 1.0, BLUE, Some(b"large")),
            slice(frame(200., 0., 100., 100.), 1.0, BLUE, None),
        ];
        let captured = composite_slices(frame(90., 0., 140., 10.), &slices, false).unwrap();
        assert_eq!(captured.icc_profile.as_deref(), Some(&b"large"[..]));
    }

    #[test]
    fn refuses_a_region_off_every_display() {
        let slices = [slice(frame(0., 0., 10., 10.), 1.0, RED, None)];
        let error = composite_slices(frame(20., 20., 5., 5.), &slices, true).unwrap_err();
        assert_eq!(
            error.to_string(),
            "capture region does not intersect any display"
        );
    }

    fn request(method: Method, uri: &str) -> Request<Vec<u8>> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Vec::new())
            .unwrap()
    }

    #[test]
    fn freezes_crops_and_serves_backdrops() {
        let buffer = FreezeBuffer::default();
        assert!(!buffer.is_active());
        assert!(buffer.crop(frame(0., 0., 1., 1.)).is_none());

        let display = frame(0., 0., 10., 10.);
        buffer.set(
            vec![slice(display, 2.0, RED, Some(b"p3"))],
            HashMap::from([("overlay-0".to_string(), display)]),
            true,
        );
        assert!(buffer.is_active());
        let captured = buffer.crop(frame(1., 1., 2., 3.)).unwrap().unwrap();
        assert_eq!(captured.image.dimensions(), (4, 6));
        let backdrop = buffer.backdrop("overlay-0").unwrap();
        let reader = png::Decoder::new(Cursor::new(&backdrop))
            .read_info()
            .unwrap();
        assert_eq!((reader.info().width, reader.info().height), (20, 20));
        assert_eq!(reader.info().icc_profile.as_deref(), Some(&b"p3"[..]));

        let found = buffer
            .protocol_response(&request(
                Method::GET,
                "shot://localhost/freeze/overlay-0?t=1",
            ))
            .unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        assert_eq!(found.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(found.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(found.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(found.body(), &backdrop);

        let missing = buffer
            .protocol_response(&request(
                Method::GET,
                "http://shot.localhost/freeze/overlay-1",
            ))
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");

        let preflight = buffer
            .protocol_response(&request(
                Method::OPTIONS,
                "shot://localhost/freeze/overlay-0",
            ))
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);

        assert!(
            buffer
                .protocol_response(&request(Method::GET, "shot://localhost/thumb/abc"))
                .is_none()
        );

        buffer.clear();
        assert!(!buffer.is_active());
        assert!(buffer.backdrop("overlay-0").is_none());
        let cleared = buffer
            .protocol_response(&request(Method::GET, "shot://localhost/freeze/overlay-0"))
            .unwrap();
        assert_eq!(cleared.status(), StatusCode::NOT_FOUND);
    }
}
