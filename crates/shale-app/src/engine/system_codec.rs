//! Decodes HEIC and AVIF pictures with the codecs of the operating system.
//!
//! Shale has no decoder of its own for them. HEIC needs an HEVC decoder, which exists only
//! as a large C++ library and is covered by patents. A decoder for AVIF would add several
//! megabytes to the download.

use image::DynamicImage;

use super::foreign_image::ForeignFormat;

/// A picture as the operating system decoded it.
#[derive(Debug)]
pub(super) struct SystemPicture {
    /// Upright. On macOS it is at most as large as a stored image can be.
    pub(super) image: DynamicImage,
    /// Upright width and height of the picture in the file.
    pub(super) original_size: (u32, u32),
}

/// Decodes the main picture to upright 8-bit RGB or RGBA.
///
/// CPU bound: call it from `tokio::task::spawn_blocking`.
///
/// # Errors
/// Returns what to tell the user when this system cannot read the picture, or when it has
/// more than `max_pixels` pixels.
pub(super) fn decode(
    bytes: &[u8],
    format: ForeignFormat,
    max_pixels: u64,
) -> Result<SystemPicture, String> {
    // Image I/O reports a cut-off file as complete and fills in the missing part.
    if !has_complete_picture_data(bytes) {
        return Err(unreadable_message(format));
    }
    #[cfg(target_os = "macos")]
    let decoded = macos::decode(bytes, max_pixels);
    #[cfg(windows)]
    let decoded = windows_imaging::decode(bytes, max_pixels);
    #[cfg(not(any(target_os = "macos", windows)))]
    let decoded = {
        let _ = (bytes, max_pixels);
        Err(DecodeError::Unreadable)
    };
    decoded.map_err(|error| match error {
        #[cfg(any(target_os = "macos", windows))]
        DecodeError::TooManyPixels => "it has too many pixels".to_owned(),
        DecodeError::Unreadable => unreadable_message(format),
    })
}

/// Whether a HEIF file holds all of its header and picture data, going by the sizes that its
/// top-level boxes announce. Data that some phones append after them is ignored.
fn has_complete_picture_data(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    let (mut has_header, mut has_picture) = (false, false);
    while let Some((size, after_size)) = rest.split_first_chunk::<4>()
        && let Some((kind, after_kind)) = after_size.split_first_chunk::<4>()
    {
        let size = match u32::from_be_bytes(*size) {
            // The box reaches to the end of the file.
            0 => rest.len() as u64,
            // The real size follows as a 64-bit number.
            1 => after_kind
                .first_chunk::<8>()
                .map_or(u64::MAX, |size| u64::from_be_bytes(*size)),
            size => size.into(),
        };
        let content = usize::try_from(size)
            .ok()
            .filter(|&size| size >= 8)
            .and_then(|size| rest.split_at_checked(size));
        let Some((content, next)) = content else {
            return has_header && has_picture && !matches!(kind, b"meta" | b"mdat");
        };
        match kind {
            b"meta" => {
                has_header = true;
                // Small pictures can be inside of the header.
                has_picture |= content.windows(4).any(|name| name == b"idat");
            }
            b"mdat" => has_picture = true,
            _ => {}
        }
        rest = next;
    }
    has_header && has_picture
}

#[derive(Debug, PartialEq, Eq)]
enum DecodeError {
    #[cfg(any(target_os = "macos", windows))]
    TooManyPixels,
    Unreadable,
}

fn unreadable_message(format: ForeignFormat) -> String {
    let name = format.name();
    let reason = if cfg!(target_os = "macos") {
        match format {
            ForeignFormat::Avif => {
                "macOS could not read this AVIF image. It may be damaged, and AVIF needs macOS 13 \
                 or later."
            }
            _ => "macOS could not read this HEIC image. It may be damaged.",
        }
    } else if cfg!(windows) {
        match format {
            ForeignFormat::Avif => {
                "Windows could not read this AVIF image. Install \"HEIF Image Extensions\" and \
                 \"AV1 Video Extension\" from the Microsoft Store and attach it again."
            }
            _ => {
                "Windows could not read this HEIC image. Install \"HEIF Image Extensions\" and \
                 \"HEVC Video Extensions\" from the Microsoft Store and attach it again."
            }
        }
    } else {
        return format!(
            "{name} is not supported on Linux, which has no built-in decoder for it. \
             Export the picture as JPEG or PNG and attach that."
        );
    };
    format!("{reason} You can also export the picture as JPEG or PNG and attach that.")
}

/// Turns 8-bit RGBA with colors already multiplied by alpha into an image.
#[cfg(target_os = "macos")]
fn image_from_premultiplied(width: u32, height: u32, mut rgba: Vec<u8>) -> Option<DynamicImage> {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    image::RgbaImage::from_raw(width, height, rgba).map(DynamicImage::ImageRgba8)
}

#[cfg(target_os = "macos")]
mod macos {
    //! Bindings to Image I/O, which is part of macOS.

    use std::ffi::c_void;
    use std::ptr;

    use super::{DecodeError, SystemPicture, image_from_premultiplied};

    type CfRef = *const c_void;

    #[repr(C)]
    struct CgRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    const CF_NUMBER_SINT64_TYPE: isize = 4;
    /// `kCGImageAlphaPremultipliedLast`: RGBA in this byte order.
    const ALPHA_PREMULTIPLIED_LAST: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CfRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFRelease(object: CfRef);
        fn CFDataCreate(allocator: CfRef, bytes: *const u8, length: isize) -> CfRef;
        fn CFNumberCreate(allocator: CfRef, number_type: isize, value: *const c_void) -> CfRef;
        fn CFNumberGetValue(number: CfRef, number_type: isize, value: *mut c_void) -> u8;
        fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
        fn CFDictionaryCreate(
            allocator: CfRef,
            keys: *const CfRef,
            values: *const CfRef,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CfRef;
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        static kCGImagePropertyPixelWidth: CfRef;
        static kCGImagePropertyPixelHeight: CfRef;
        static kCGImageSourceCreateThumbnailFromImageAlways: CfRef;
        static kCGImageSourceCreateThumbnailWithTransform: CfRef;
        static kCGImageSourceThumbnailMaxPixelSize: CfRef;
        fn CGImageSourceCreateWithData(data: CfRef, options: CfRef) -> CfRef;
        fn CGImageSourceGetPrimaryImageIndex(source: CfRef) -> usize;
        fn CGImageSourceCopyPropertiesAtIndex(source: CfRef, index: usize, options: CfRef)
        -> CfRef;
        fn CGImageSourceCreateThumbnailAtIndex(
            source: CfRef,
            index: usize,
            options: CfRef,
        ) -> CfRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGColorSpaceSRGB: CfRef;
        fn CGColorSpaceCreateWithName(name: CfRef) -> CfRef;
        fn CGImageGetWidth(image: CfRef) -> usize;
        fn CGImageGetHeight(image: CfRef) -> usize;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            color_space: CfRef,
            bitmap_info: u32,
        ) -> CfRef;
        fn CGContextDrawImage(context: CfRef, rect: CgRect, image: CfRef);
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    /// An object that this module owns and releases. Core Graphics objects are Core
    /// Foundation objects too.
    struct Owned(CfRef);

    impl Owned {
        /// Takes over the result of a function named "Create" or "Copy", which is null when
        /// the function failed.
        fn new(object: CfRef) -> Result<Self, DecodeError> {
            if object.is_null() {
                Err(DecodeError::Unreadable)
            } else {
                Ok(Self(object))
            }
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the object is not null and this is its only owner.
            unsafe { CFRelease(self.0) }
        }
    }

    /// Releases temporary objects of the frameworks. Worker threads have no pool of their
    /// own, so those objects would stay until the thread ends.
    struct AutoreleasePool(*mut c_void);

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            // SAFETY: pushed on this thread by `decode`, and pools end in reverse order.
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }

    fn positive_number(dictionary: &Owned, key: CfRef) -> Option<u64> {
        let mut value = 0_i64;
        // SAFETY: the dictionary is alive, `key` is a constant of the framework, and
        // `value` has the size of the requested number type.
        let is_read = unsafe {
            let number = CFDictionaryGetValue(dictionary.0, key);
            !number.is_null()
                && CFNumberGetValue(number, CF_NUMBER_SINT64_TYPE, (&raw mut value).cast()) != 0
        };
        u64::try_from(value)
            .ok()
            .filter(|&value| is_read && value > 0)
    }

    pub(super) fn decode(bytes: &[u8], max_pixels: u64) -> Result<SystemPicture, DecodeError> {
        let length = isize::try_from(bytes.len()).map_err(|_| DecodeError::Unreadable)?;
        // SAFETY: the pool ends on this thread when the function returns. It is declared
        // first, so it outlives all objects below.
        let _pool = AutoreleasePool(unsafe { objc_autoreleasePoolPush() });

        // SAFETY: `bytes` is valid for `length` bytes, and the data object copies them.
        let data = Owned::new(unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), length) })?;
        // SAFETY: `data` is a valid data object. The options may be null.
        let source = Owned::new(unsafe { CGImageSourceCreateWithData(data.0, ptr::null()) })?;
        // SAFETY: `source` is a valid image source.
        let index = unsafe { CGImageSourceGetPrimaryImageIndex(source.0) };

        // This reads only the header.
        // SAFETY: `source` is valid, and an unknown index gives null.
        let properties = Owned::new(unsafe {
            CGImageSourceCopyPropertiesAtIndex(source.0, index, ptr::null())
        })?;
        // SAFETY: both constants exist since macOS 10.4.
        let (width_key, height_key) =
            unsafe { (kCGImagePropertyPixelWidth, kCGImagePropertyPixelHeight) };
        let width = positive_number(&properties, width_key).ok_or(DecodeError::Unreadable)?;
        let height = positive_number(&properties, height_key).ok_or(DecodeError::Unreadable)?;
        if width.saturating_mul(height) > max_pixels {
            return Err(DecodeError::TooManyPixels);
        }
        let side = |length: u64| u32::try_from(length).map_err(|_| DecodeError::Unreadable);
        let (original_width, original_height) = (side(width)?, side(height)?);

        // The "thumbnail" is the whole picture, turned upright and at most as large as a
        // stored image can be. This keeps the pixel copy below small.
        let max_side = shale_providers::PORTABLE_IMAGE_LIMITS
            .max_dimension
            .map_or(width.max(height), |max| width.max(height).min(max.into()));
        let max_side = i64::try_from(max_side).map_err(|_| DecodeError::Unreadable)?;
        // SAFETY: the pointer is valid for a 64-bit integer, as the type says.
        let max_side = Owned::new(unsafe {
            CFNumberCreate(
                ptr::null(),
                CF_NUMBER_SINT64_TYPE,
                (&raw const max_side).cast(),
            )
        })?;
        // SAFETY: keys and values are valid objects, both arrays have three elements, and
        // the dictionary retains what it holds.
        let options = Owned::new(unsafe {
            let keys = [
                kCGImageSourceCreateThumbnailFromImageAlways,
                kCGImageSourceCreateThumbnailWithTransform,
                kCGImageSourceThumbnailMaxPixelSize,
            ];
            let values = [kCFBooleanTrue, kCFBooleanTrue, max_side.0];
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                3,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        })?;
        // SAFETY: `source` and `options` are valid.
        let picture =
            Owned::new(unsafe { CGImageSourceCreateThumbnailAtIndex(source.0, index, options.0) })?;

        // SAFETY: `picture` is a valid image.
        let (width, height) = unsafe { (CGImageGetWidth(picture.0), CGImageGetHeight(picture.0)) };
        let mut rgba = vec![0_u8; width * height * 4];
        // Drawing also converts the colors, which are often Display P3 or HDR, to sRGB.
        // SAFETY: the constant exists since macOS 10.5.
        let srgb = Owned::new(unsafe { CGColorSpaceCreateWithName(kCGColorSpaceSRGB) })?;
        // SAFETY: `rgba` has `height` rows of `width * 4` bytes and is neither moved nor
        // read until the context is released.
        let context = Owned::new(unsafe {
            CGBitmapContextCreate(
                rgba.as_mut_ptr().cast(),
                width,
                height,
                8,
                width * 4,
                srgb.0,
                ALPHA_PREMULTIPLIED_LAST,
            )
        })?;
        let area = CgRect {
            x: 0.0,
            y: 0.0,
            width: width as f64,
            height: height as f64,
        };
        // SAFETY: the context and the image are valid.
        unsafe { CGContextDrawImage(context.0, area, picture.0) };
        drop(context);

        let side = |length: usize| u32::try_from(length).map_err(|_| DecodeError::Unreadable);
        let image = image_from_premultiplied(side(width)?, side(height)?, rgba)
            .ok_or(DecodeError::Unreadable)?;
        // The size in the header is that before a rotation.
        let is_turned = (original_width > original_height) != (width > height)
            && original_width != original_height;
        let original_size = if is_turned {
            (original_height, original_width)
        } else {
            (original_width, original_height)
        };
        Ok(SystemPicture {
            image,
            original_size,
        })
    }
}

#[cfg(windows)]
mod windows_imaging {
    //! The Windows Imaging Component. Its codecs for HEIC and AVIF come from the Microsoft
    //! Store and are not on every PC.

    use image::{DynamicImage, RgbaImage};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
        WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };

    use super::{DecodeError, SystemPicture};

    impl From<windows::core::Error> for DecodeError {
        fn from(error: windows::core::Error) -> Self {
            tracing::debug!(%error, "Windows could not decode an image");
            Self::Unreadable
        }
    }

    /// Ends the use of COM on this thread.
    struct ComGuard;

    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: made only after a successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() }
        }
    }

    pub(super) fn decode(bytes: &[u8], max_pixels: u64) -> Result<SystemPicture, DecodeError> {
        // SAFETY: balanced by the guard, which outlives all COM objects below. If the thread
        // already uses COM in another mode, this fails and the objects still work.
        let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .is_ok()
            // Not `then_some`: that would build the guard, and so drop it, after a failure too.
            .then(|| ComGuard);

        // SAFETY: plain COM calls with valid arguments. The stream does not copy `bytes`,
        // which outlive it.
        let frame = unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            let decoder = factory.CreateDecoderFromStream(
                &stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )?;
            decoder.GetFrame(0)?
        };
        let (mut width, mut height) = (0_u32, 0_u32);
        // SAFETY: both pointers are valid for the call.
        unsafe { frame.GetSize(&raw mut width, &raw mut height)? };
        if u64::from(width) * u64::from(height) > max_pixels {
            return Err(DecodeError::TooManyPixels);
        }
        let row_bytes = width.checked_mul(4).ok_or(DecodeError::Unreadable)?;
        let mut rgba = vec![0_u8; row_bytes as usize * height as usize];
        // SAFETY: `rgba` holds `height` rows of `row_bytes` bytes. A null rectangle means the
        // whole picture.
        unsafe {
            let converted = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &frame)?;
            converted.CopyPixels(std::ptr::null(), row_bytes, &mut rgba)?;
        }
        let image = RgbaImage::from_raw(width, height, rgba).ok_or(DecodeError::Unreadable)?;
        Ok(SystemPicture {
            image: DynamicImage::ImageRgba8(image),
            original_size: (width, height),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_PIXELS: u64 = 1_000_000;
    /// 64x32 pixels, left half red and right half blue, stored with a rotation of 90 degrees
    /// clockwise like a portrait photo of an iPhone.
    const ROTATED_HEIC: &[u8] = include_bytes!("../../tests/fixtures/rotated.heic");
    /// The same picture without a rotation.
    const AVIF: &[u8] = include_bytes!("../../tests/fixtures/picture.avif");

    #[test]
    fn cut_off_files_are_recognized() {
        for file in [ROTATED_HEIC, AVIF] {
            assert!(has_complete_picture_data(file));
            assert!(has_complete_picture_data(
                &[file, b"appended data"].concat()
            ));
            for length in 0..file.len() {
                assert!(!has_complete_picture_data(&file[..length]), "{length}");
            }
        }
    }

    #[test]
    fn unreadable_images_name_the_format_and_a_way_out() {
        for format in [ForeignFormat::Heic, ForeignFormat::Avif] {
            let error = decode(b"\0\0\0\x18ftyp", format, MAX_PIXELS).expect_err("no picture");
            assert!(error.contains(format.name()), "{error}");
            assert!(error.contains("as JPEG or PNG"), "{error}");
        }
    }

    #[cfg(target_os = "macos")]
    fn assert_colors(image: &DynamicImage, red_at: (u32, u32), blue_at: (u32, u32)) {
        let image = image.to_rgb8();
        let [red, green, blue] = image.get_pixel(red_at.0, red_at.1).0;
        assert!(red > 180 && green < 70 && blue < 70, "{red} {green} {blue}");
        let [red, green, blue] = image.get_pixel(blue_at.0, blue_at.1).0;
        assert!(blue > 180 && green < 70 && red < 70, "{red} {green} {blue}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_decodes_heic_upright() {
        let picture = decode(ROTATED_HEIC, ForeignFormat::Heic, MAX_PIXELS).expect("decodes");
        assert_eq!(picture.original_size, (32, 64));
        let image = picture.image;
        assert_eq!((image.width(), image.height()), (32, 64));
        assert_colors(&image, (16, 10), (16, 54));
    }

    /// Without the codecs of the Microsoft Store, as on CI, the message says what to install.
    #[cfg(windows)]
    #[test]
    fn windows_decodes_heic_or_says_what_to_install() {
        match decode(ROTATED_HEIC, ForeignFormat::Heic, MAX_PIXELS) {
            Ok(picture) => assert_eq!(picture.original_size, (32, 64)),
            Err(error) => assert!(error.contains("HEVC Video Extensions"), "{error}"),
        }
        match decode(AVIF, ForeignFormat::Avif, MAX_PIXELS) {
            Ok(picture) => assert_eq!(picture.original_size, (64, 32)),
            Err(error) => assert!(error.contains("AV1 Video Extension"), "{error}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_decodes_avif_when_the_system_can() {
        // AVIF needs macOS 13, so an older system gives the message instead.
        match decode(AVIF, ForeignFormat::Avif, MAX_PIXELS) {
            Ok(SystemPicture { image, .. }) => {
                assert_eq!((image.width(), image.height()), (64, 32));
                assert_colors(&image, (10, 16), (54, 16));
            }
            Err(error) => assert!(error.contains("macOS 13"), "{error}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn size_is_checked_before_decoding_and_cut_off_files_are_refused() {
        let error = decode(ROTATED_HEIC, ForeignFormat::Heic, 100).expect_err("too large");
        assert!(error.contains("too many pixels"), "{error}");
        let cut = &ROTATED_HEIC[..ROTATED_HEIC.len() - 40];
        assert!(decode(cut, ForeignFormat::Heic, MAX_PIXELS).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn transparent_colors_are_restored() {
        let image = image_from_premultiplied(2, 1, vec![100, 50, 0, 128, 9, 8, 7, 255])
            .expect("two pixels")
            .into_rgba8();
        assert_eq!(image.get_pixel(0, 0).0, [199, 100, 0, 128]);
        assert_eq!(image.get_pixel(1, 0).0, [9, 8, 7, 255]);
    }
}
