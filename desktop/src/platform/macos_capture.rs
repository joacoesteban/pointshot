use crate::capture::{CapturedImage, DisplaySlice};
use crate::tree::Frame;
use anyhow::Context as _;
use block2::RcBlock;
use core_graphics::display::CGDisplay;
use image::RgbaImage;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol};
use objc2::{AnyThread as _, class, msg_send, sel};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeTIFF};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapInfo, CGColorSpace, CGContext, CGDataProvider,
    CGDirectDisplayID, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{NSArray, NSData, NSError, NSSize};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCScreenshotManager, SCShareableContent,
    SCStreamConfiguration, SCWindow,
};
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;
use tauri::AppHandle;

const TIMEOUT: Duration = Duration::from_secs(5);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    // Restated because objc2-core-graphics gates it behind a feature this crate does not enable, and its wrapper panics on NULL, which a display without a profile returns.
    fn CGDisplayCopyColorSpace(display: CGDirectDisplayID) -> Option<NonNull<CGColorSpace>>;
}

// ScreenCaptureKit answers on a queue of its own. What it hands back, shareable content and CGImages, is immutable, so reading it from the waiting thread is sound.
struct Handoff<T>(T);
unsafe impl<T> Send for Handoff<T> {}

impl<T> Handoff<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

type Answer<T> = Result<Handoff<T>, String>;

#[derive(Clone, Copy)]
struct Layout {
    bgr: bool,
    premultiplied: bool,
    opaque: bool,
}

fn answer<T>(value: Option<T>, error: *mut NSError) -> Answer<T> {
    match (value, unsafe { error.as_ref() }) {
        (_, Some(error)) => Err(error.localizedDescription().to_string()),
        (Some(value), None) => Ok(Handoff(value)),
        (None, None) => Err("ScreenCaptureKit answered with nothing".into()),
    }
}

fn wait<T>(answers: &mpsc::Receiver<Answer<T>>) -> anyhow::Result<T> {
    match answers.recv_timeout(TIMEOUT) {
        Ok(Ok(Handoff(value))) => Ok(value),
        Ok(Err(reason)) => Err(anyhow::anyhow!(reason)),
        Err(_) => Err(anyhow::anyhow!("ScreenCaptureKit did not answer in time")),
    }
}

// SCScreenshotManager and SCContentFilter's pointPixelScale arrived in macOS 14, and sending their selectors earlier aborts.
fn supported() -> anyhow::Result<()> {
    match AnyClass::get(c"SCScreenshotManager") {
        Some(_) => Ok(()),
        None => anyhow::bail!("Pointshot captures the screen on macOS 14 or later"),
    }
}

fn shareable_content() -> anyhow::Result<Retained<SCShareableContent>> {
    supported()?;
    let (reply, answers) = mpsc::channel();
    // Completion handler arguments are borrowed, not +1, so they are retained before the handler returns.
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            reply
                .send(answer(unsafe { Retained::retain(content) }, error))
                .ok();
        },
    );
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, true, &handler,
        );
    }
    wait(&answers)
}

fn capture_image(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
) -> anyhow::Result<CFRetained<CGImage>> {
    let (reply, answers) = mpsc::channel();
    let handler = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let image = NonNull::new(image).map(|image| unsafe { CFRetained::retain(image) });
        reply.send(answer(image, error)).ok();
    });
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            config,
            Some(&handler),
        );
    }
    wait(&answers)
}

// SCRunningApplication's processID is behind the crate's libc feature, which is not enabled.
fn process_id(application: &SCRunningApplication) -> i32 {
    unsafe { msg_send![application, processID] }
}

fn own_applications(
    content: &SCShareableContent,
    own_pid: i32,
) -> Retained<NSArray<SCRunningApplication>> {
    let own: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
        .iter()
        .filter(|application| process_id(application) == own_pid)
        .collect();
    NSArray::from_retained_slice(&own)
}

fn frame_of(
    CGRect {
        origin: CGPoint { x, y },
        size: CGSize { width, height },
    }: CGRect,
) -> Frame {
    Frame {
        x,
        y,
        width,
        height,
    }
}

fn rect_of(
    Frame {
        x,
        y,
        width,
        height,
    }: Frame,
) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

fn pixels(points: f64, scale: f64) -> usize {
    (points * scale).round().max(1.) as usize
}

fn mode_scale(display: CGDirectDisplayID) -> f64 {
    CGDisplay::new(display)
        .display_mode()
        .map(|mode| (mode.pixel_width(), mode.width()))
        .and_then(|(pixel_width, width)| match width {
            0 => None,
            width => Some(pixel_width as f64 / width as f64),
        })
        .unwrap_or(1.)
}

fn display_filter(
    display: &SCDisplay,
    excluded: &NSArray<SCRunningApplication>,
) -> (Retained<SCContentFilter>, f64) {
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            display,
            excluded,
            &NSArray::new(),
        )
    };
    let scale = match f64::from(unsafe { filter.pointPixelScale() }) {
        scale if scale > 0. => scale.max(1.),
        _ => mode_scale(unsafe { display.displayID() }),
    };
    (filter, scale)
}

fn configuration(width: usize, height: usize) -> Retained<SCStreamConfiguration> {
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setShowsCursor(false);
        config.setCapturesAudio(false);
        config.setScalesToFit(false);
    }
    config
}

fn slice(
    display: &SCDisplay,
    excluded: &NSArray<SCRunningApplication>,
    area: Frame,
) -> anyhow::Result<DisplaySlice> {
    let display_frame = frame_of(unsafe { display.frame() });
    let (filter, scale) = display_filter(display, excluded);
    let config = configuration(pixels(area.width, scale), pixels(area.height, scale));
    unsafe {
        config.setSourceRect(rect_of(Frame {
            x: area.x - display_frame.x,
            y: area.y - display_frame.y,
            ..area
        }));
    }
    let image = capture_image(&filter, &config)?;
    let (image, icc_profile) =
        cg_image_to_rgba_and_icc(&image, Some(unsafe { display.displayID() }))?;
    Ok(DisplaySlice {
        frame: area,
        scale,
        image,
        icc_profile,
    })
}

pub fn capture_frame(frame: Frame, own_pid: i32) -> anyhow::Result<CapturedImage> {
    let content = shareable_content()?;
    let excluded = own_applications(&content, own_pid);
    let slices = unsafe { content.displays() }
        .iter()
        .filter_map(|display| {
            crate::capture::intersect(frame, frame_of(unsafe { display.frame() }))
                .map(|area| slice(&display, &excluded, area))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    crate::capture::composite_slices(frame, &slices, true)
}

pub fn capture_displays(own_pid: i32) -> anyhow::Result<Vec<DisplaySlice>> {
    let content = shareable_content()?;
    let excluded = own_applications(&content, own_pid);
    unsafe { content.displays() }
        .iter()
        .map(|display| slice(&display, &excluded, frame_of(unsafe { display.frame() })))
        .collect()
}

fn display_under(content: &SCShareableContent, frame: Frame) -> Option<CGDirectDisplayID> {
    let center = frame.center();
    unsafe { content.displays() }
        .iter()
        .find(|display| frame_of(unsafe { display.frame() }).contains(center))
        .map(|display| unsafe { display.displayID() })
}

pub fn capture_window(window_id: u32) -> anyhow::Result<CapturedImage> {
    let content = shareable_content()?;
    let window: Retained<SCWindow> = unsafe { content.windows() }
        .iter()
        .find(|window| unsafe { window.windowID() } == window_id)
        .with_context(|| format!("window {window_id} is not on screen"))?;
    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
    };
    let window_frame = frame_of(unsafe { window.frame() });
    let scale = f64::from(unsafe { filter.pointPixelScale() }).max(1.);
    let content_frame = match frame_of(unsafe { filter.contentRect() }) {
        Frame { width, height, .. } if width <= 0. || height <= 0. => window_frame,
        content_frame => content_frame,
    };
    let config = configuration(
        pixels(content_frame.width, scale),
        pixels(content_frame.height, scale),
    );
    unsafe {
        config.setIgnoreShadowsSingleWindow(false);
        config.setShouldBeOpaque(false);
        if config.respondsToSelector(sel!(setIncludeChildWindows:)) {
            config.setIncludeChildWindows(true);
        }
    }
    let image = capture_image(&filter, &config)?;
    let (image, icc_profile) =
        cg_image_to_rgba_and_icc(&image, display_under(&content, window_frame))?;
    Ok(CapturedImage {
        image,
        scale: Some(scale),
        icc_profile,
    })
}

fn icc_of(space: Option<&CGColorSpace>) -> Option<Vec<u8>> {
    CGColorSpace::icc_data(space).map(|data| data.to_vec())
}

fn display_icc(display: CGDirectDisplayID) -> Option<Vec<u8>> {
    let space = unsafe { CGDisplayCopyColorSpace(display) }
        .map(|space| unsafe { CFRetained::from_raw(space) })?;
    icc_of(Some(&space))
}

// Only byte layouts that keep alpha, or its padding, in the fourth byte read straight; the rest are redrawn.
fn layout_of(image: &CGImage) -> Option<Layout> {
    let image = Some(image);
    let info = CGImage::bitmap_info(image);
    let order = CGImageByteOrderInfo(info.0 & CGBitmapInfo::ByteOrderInfoMask.0);
    let float = info.0 & CGBitmapInfo::ComponentInfoMask.0;
    let pixel = (
        CGImage::bits_per_component(image),
        CGImage::bits_per_pixel(image),
        float,
    );
    let alpha_first = match order {
        CGImageByteOrderInfo::Order32Little => true,
        CGImageByteOrderInfo::Order32Big | CGImageByteOrderInfo::OrderDefault => false,
        _ => return None,
    };
    let layout = |premultiplied, opaque| Layout {
        bgr: alpha_first,
        premultiplied,
        opaque,
    };
    match (pixel, alpha_first, CGImage::alpha_info(image)) {
        ((8, 32, 0), true, CGImageAlphaInfo::PremultipliedFirst)
        | ((8, 32, 0), false, CGImageAlphaInfo::PremultipliedLast) => Some(layout(true, false)),
        ((8, 32, 0), true, CGImageAlphaInfo::First)
        | ((8, 32, 0), false, CGImageAlphaInfo::Last) => Some(layout(false, false)),
        ((8, 32, 0), true, CGImageAlphaInfo::NoneSkipFirst)
        | ((8, 32, 0), false, CGImageAlphaInfo::NoneSkipLast) => Some(layout(false, true)),
        _ => None,
    }
}

fn read_pixels(image: &CGImage, layout: Layout) -> anyhow::Result<RgbaImage> {
    let data = CGImage::data_provider(Some(image))
        .and_then(|provider| CGDataProvider::data(Some(&provider)))
        .context("the capture has no pixels")?;
    let Layout {
        bgr,
        premultiplied,
        opaque,
    } = layout;
    crate::capture::unpack_pixels(
        // SAFETY: data copied out of a provider is immutable and outlives the borrow.
        unsafe { data.as_bytes_unchecked() },
        u32::try_from(CGImage::width(Some(image)))?,
        u32::try_from(CGImage::height(Some(image)))?,
        CGImage::bytes_per_row(Some(image)),
        bgr,
        premultiplied,
        opaque,
    )
}

// Drawing into a context in the image's own color space reorders the bytes without converting the colors.
fn redraw(image: &CGImage) -> anyhow::Result<RgbaImage> {
    let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    let bytes_per_row = width * 4;
    let mut buffer = vec![0u8; bytes_per_row * height];
    let space = CGImage::color_space(Some(image));
    let context: CFRetained<CGContext> = unsafe {
        CGBitmapContextCreate(
            buffer.as_mut_ptr().cast(),
            width,
            height,
            8,
            bytes_per_row,
            space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        )
    }
    .context("the capture's color space cannot back a bitmap")?;
    CGContext::draw_image(
        Some(&context),
        CGRect::new(
            CGPoint::new(0., 0.),
            CGSize::new(width as f64, height as f64),
        ),
        Some(image),
    );
    drop(context);
    crate::capture::unpack_pixels(
        &buffer,
        u32::try_from(width)?,
        u32::try_from(height)?,
        bytes_per_row,
        false,
        true,
        false,
    )
}

fn cg_image_to_rgba_and_icc(
    image: &CGImage,
    fallback_display: Option<CGDirectDisplayID>,
) -> anyhow::Result<(RgbaImage, Option<Vec<u8>>)> {
    let icc = icc_of(CGImage::color_space(Some(image)).as_deref())
        .or_else(|| fallback_display.and_then(display_icc));
    let rgba = match layout_of(image) {
        Some(layout) => read_pixels(image, layout)?,
        None => redraw(image)?,
    };
    Ok((rgba, icc))
}

// A bitmap rep sized in points records the Retina density as the TIFF's resolution, and keeps the PNG's ICC profile.
// NSBitmapImageRep is messaged directly because objc2-app-kit types it only with the NSImageRep feature, which is not enabled.
fn tiff_in_points(data: &NSData, size: NSSize) -> Option<Retained<NSData>> {
    let rep: Option<Retained<AnyObject>> =
        unsafe { msg_send![class!(NSBitmapImageRep), imageRepWithData: data] };
    rep.and_then(|rep| {
        let () = unsafe { msg_send![&*rep, setSize: size] };
        unsafe { msg_send![&*rep, TIFFRepresentation] }
    })
}

pub fn write_clipboard_png(app: &AppHandle, png_bytes: &[u8]) -> Result<(), String> {
    let (width, height, scale) =
        crate::capture::png_dimensions_and_scale(png_bytes).map_err(|error| error.to_string())?;
    // Decode and size the TIFF off the main thread so large captures never stall UI work queued there.
    let data = NSData::from_vec(png_bytes.to_vec());
    let size = NSSize::new(f64::from(width) / scale, f64::from(height) / scale);
    let tiff = tiff_in_points(&data, size);
    let payload = Handoff((data, tiff));
    super::macos::on_main(app, move || -> Result<(), String> {
        let (data, tiff) = payload.into_inner();
        let pasteboard = NSPasteboard::generalPasteboard();
        let types = match tiff {
            Some(_) => NSArray::from_slice(&[unsafe { NSPasteboardTypePNG }, unsafe {
                NSPasteboardTypeTIFF
            }]),
            None => NSArray::from_slice(&[unsafe { NSPasteboardTypePNG }]),
        };
        pasteboard.clearContents();
        unsafe { pasteboard.declareTypes_owner(&types, None) };
        let written = pasteboard.setData_forType(Some(&data), unsafe { NSPasteboardTypePNG })
            && tiff.is_none_or(|tiff| {
                pasteboard.setData_forType(Some(&tiff), unsafe { NSPasteboardTypeTIFF })
            });
        match written {
            true => Ok(()),
            false => Err("the pasteboard refused the screenshot".into()),
        }
    })
    .ok_or_else(|| "the main thread is gone".to_string())?
}
