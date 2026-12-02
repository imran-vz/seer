//! Pictures macOS draws for Seer: any image ImageIO reads (HEIC, RAW, PSD
//! and the rest, turned the way their EXIF says), PDF pages from Core
//! Graphics, and the bitmap both are drawn into.
//!
//! Unlike `native`, nothing here touches AppKit, so every function is safe
//! to call from a background thread, and should be: decoding a photo or a
//! page takes a while.

use gpui_kit::RenderImage;
use image::{Frame, RgbaImage};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL, CGAffineTransform,
    CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetData, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality, CGPDFBox, CGPDFDocument,
    CGPDFPage,
};
use objc2_image_io::{
    CGImageSource, kCGImageSourceCreateThumbnailFromImageAlways,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceShouldCacheImmediately,
    kCGImageSourceThumbnailMaxPixelSize,
};
use smallvec::SmallVec;
use std::path::Path;
use std::sync::Arc;

/// Draws into a `width` × `height` bitmap and hands it over the way GPUI
/// takes it: BGRA in memory, straight alpha. `draw` sees Core Graphics'
/// coordinates, origin at the bottom left.
pub fn bitmap(
    width: usize,
    height: usize,
    draw: impl FnOnce(&CGContext),
) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 {
        return None;
    }
    let space = CGColorSpace::new_device_rgb()?;
    let layout = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: Core Graphics allocates the buffer itself (null data), sized
    // from the width, height and row bytes given here, and it lives as long
    // as `context`, which outlives the slice read from it.
    let mut bgra = unsafe {
        let context = CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            layout,
        )?;
        draw(&context);
        let data = CGBitmapContextGetData(Some(&context)) as *const u8;
        if data.is_null() {
            return None;
        }
        std::slice::from_raw_parts(data, width * height * 4).to_vec()
    };
    // Core Graphics premultiplies alpha; GPUI expects straight alpha.
    for px in bgra.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    render_image(width as u32, height as u32, bgra)
}

/// A picture GPUI can draw, from BGRA pixels with straight alpha and no
/// row padding. `None` when `bgra` is not `width` × `height`.
pub fn render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buffer = RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(buffer),
        1,
    ))))
}

/// The image at `path`, no larger than `max_pixels` on its long side and
/// turned upright. `None` when ImageIO can't read it.
pub fn image(path: &Path, max_pixels: usize) -> Option<Arc<RenderImage>> {
    let url = CFURL::from_file_path(path)?;
    // SAFETY: the URL is valid for the call, and a null options dictionary
    // is allowed.
    let source = unsafe { CGImageSource::with_url(&url, None) }?;
    let yes = CFBoolean::new(true);
    let max = CFNumber::new_i64(max_pixels as i64);
    // SAFETY: the keys are ImageIO's own constants, which are always set.
    let keys: [&CFString; 4] = unsafe {
        [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceShouldCacheImmediately,
            kCGImageSourceThumbnailMaxPixelSize,
        ]
    };
    let values: [&CFType; 4] = [yes.as_ref(), yes.as_ref(), yes.as_ref(), max.as_ref()];
    let options = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: the options dictionary maps ImageIO's keys to the CF types it
    // documents for them (booleans and a number).
    let picture = unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }?;
    let (width, height) = (
        CGImage::width(Some(&picture)),
        CGImage::height(Some(&picture)),
    );
    bitmap(width, height, |context| {
        CGContext::set_interpolation_quality(Some(context), CGInterpolationQuality::High);
        let rect = CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64));
        CGContext::draw_image(Some(context), rect, Some(&picture));
    })
}

/// The size in points of each page of the PDF at `path`, as it is shown
/// (a page rotated a quarter turn is wider than it is tall). Empty when it
/// can't be opened, or is locked with a password.
pub fn pdf_pages(path: &Path) -> Vec<(f32, f32)> {
    let Some(document) = open_pdf(path) else {
        return Vec::new();
    };
    (1..=CGPDFDocument::number_of_pages(Some(&document)))
        .filter_map(|number| CGPDFDocument::page(Some(&document), number))
        .map(|page| {
            let (width, height) = shown_size(&page);
            (width as f32, height as f32)
        })
        .collect()
}

/// Page `index` (from zero) of the PDF at `path`, drawn `width` pixels
/// wide on white, as paper is.
pub fn pdf_page(path: &Path, index: usize, width: usize) -> Option<Arc<RenderImage>> {
    let document = open_pdf(path)?;
    let page = CGPDFDocument::page(Some(&document), index + 1)?;
    let (page_width, page_height) = shown_size(&page);
    let scale = width as f64 / page_width;
    let height = (page_height * scale).round() as usize;
    bitmap(width, height, |context| {
        let c = Some(context);
        CGContext::set_rgb_fill_color(c, 1., 1., 1., 1.);
        CGContext::fill_rect(
            c,
            CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64)),
        );
        CGContext::scale_ctm(c, scale, scale);
        // Drawn into a rectangle of the page's own shown size, the
        // transform only turns and moves the page: it never scales up,
        // which is why the scale above is applied separately.
        let shown = CGRect::new(CGPoint::ZERO, CGSize::new(page_width, page_height));
        let transform: CGAffineTransform =
            CGPDFPage::drawing_transform(Some(&page), CGPDFBox::CropBox, shown, 0, true);
        CGContext::concat_ctm(c, transform);
        CGContext::draw_pdf_page(c, Some(&page));
    })
}

fn open_pdf(path: &Path) -> Option<CFRetained<CGPDFDocument>> {
    let url = CFURL::from_file_path(path)?;
    let document = CGPDFDocument::with_url(Some(&url))?;
    CGPDFDocument::is_unlocked(Some(&document)).then_some(document)
}

/// A page's crop box in points, turned by its rotation.
fn shown_size(page: &CGPDFPage) -> (f64, f64) {
    let rect = CGPDFPage::box_rect(Some(page), CGPDFBox::CropBox);
    match CGPDFPage::rotation_angle(Some(page)).rem_euclid(180) {
        90 => (rect.size.height, rect.size.width),
        _ => (rect.size.width, rect.size.height),
    }
}
