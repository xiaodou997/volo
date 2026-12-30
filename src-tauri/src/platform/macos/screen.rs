//! One-shot, primary-display capture with ScreenCaptureKit.
//! No persistent stream, helper process, clipboard or temporary image files.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use base64::Engine as _;
use block2::RcBlock;
use objc2::exception::catch;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSBitmapImageRepPropertyKey};
use objc2_core_graphics::{
    CGImage, CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCScreenshotManager, SCShareableContent,
    SCStreamConfiguration, SCWindow,
};

use crate::error::{Result, VoloError};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
const PNG_PREFIX: &str = "data:image/png;base64,";

fn native_error(message: impl Into<String>) -> VoloError {
    VoloError::Other(message.into())
}

fn catch_native<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match catch(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(exception) => Err(native_error(format!(
            "macOS screen capture failed: {}",
            exception
                .map(|e| e.to_string())
                .unwrap_or_else(|| "NSException".into())
        ))),
    }
}

// Callback objects are borrowed only for the duration of their invocation.
// No native pointer is transferred between Rust threads.
fn error_message(error: *mut NSError) -> Option<String> {
    // SAFETY: the caller is in the Cocoa completion callback. NSError is
    // either null or a valid object borrowed until that callback returns.
    unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string())
}

fn pixel_dimensions(width: f64, height: f64, scale: f64) -> Result<(usize, usize)> {
    fn pixels(points: f64, scale: f64) -> Result<usize> {
        let value = (points * scale).round();
        if !points.is_finite()
            || points <= 0.0
            || !scale.is_finite()
            || scale <= 0.0
            || !value.is_finite()
            || value < 1.0
            || value >= usize::MAX as f64
        {
            return Err(native_error("Invalid screen capture dimensions"));
        }
        Ok(value as usize)
    }
    Ok((pixels(width, scale)?, pixels(height, scale)?))
}

fn encode_png(image: &CGImage, expected: (usize, usize)) -> Result<String> {
    let actual = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    if actual != expected {
        return Err(native_error(format!(
            "Unexpected screen capture dimensions: expected {expected:?}, got {actual:?}"
        )));
    }
    let bitmap = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
    let properties = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
    // SAFETY: empty properties dictionary contains no invalid Objective-C values.
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
    }
    .ok_or_else(|| native_error("Failed to encode screen capture as PNG"))?;
    Ok(format!(
        "{PNG_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(png.to_vec())
    ))
}

fn wait_for_capture(rx: Receiver<Result<String>>, deadline: Instant) -> Result<String> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| native_error("macOS screen capture callback timed out or was disconnected"))?
}

fn begin_capture(
    content: &SCShareableContent,
    sender: SyncSender<Result<String>>,
    deadline: Instant,
) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(native_error(
            "macOS screen capture timed out before image request",
        ));
    }
    // SAFETY: ScreenCaptureKit objects and their borrowed arguments are used
    // inside the shareable-content callback; objc2 retains returned objects.
    let (filter, config, expected) = unsafe {
        let main = CGMainDisplayID();
        let displays = content.displays();
        let display = displays
            .iter()
            .find(|display| display.displayID() == main)
            .ok_or_else(|| native_error("Primary display is not available for capture"))?;
        let excluded = NSArray::<SCWindow>::new();
        let filter = SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &excluded,
        );
        let expected = pixel_dimensions(
            display.width() as f64,
            display.height() as f64,
            f64::from(filter.pointPixelScale()),
        )?;
        let config = SCStreamConfiguration::new();
        config.setWidth(expected.0);
        config.setHeight(expected.1);
        config.setCaptureResolution(SCCaptureResolutionType::Best);
        config.setShowsCursor(false);
        config.setCapturesAudio(false);
        (filter, config, expected)
    };

    let callback: RcBlock<dyn Fn(*mut CGImage, *mut NSError)> =
        RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
            // If the caller already timed out, do not encode or return a late image.
            if Instant::now() >= deadline {
                return;
            }
            let result = autoreleasepool(|_| {
                catch_native(|| {
                    if let Some(message) = error_message(error) {
                        return Err(native_error(format!(
                            "ScreenCaptureKit image capture failed: {message}"
                        )));
                    }
                    // SAFETY: the image is borrowed for the duration of the callback.
                    let image = unsafe { image.as_ref() }
                        .ok_or_else(|| native_error("ScreenCaptureKit returned no image"))?;
                    encode_png(image, expected)
                })
            });
            // Non-blocking: a late or duplicate callback cannot hang a system queue.
            let _ = sender.try_send(result);
        });
    // SAFETY: filter/config are retained for the call. Apple's asynchronous
    // completion-handler contract copies the block and owns request state.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &config,
            Some(&callback),
        )
    };
    Ok(())
}

fn capture_permission(
    allow_prompt: bool,
    preflight: impl FnOnce() -> bool,
    request: impl FnOnce() -> bool,
) -> bool {
    preflight() || (allow_prompt && request())
}

/// The one-image legacy API captures only the primary display. A background
/// workflow must not trigger an OS authorization prompt; foreground calls
/// may request permission after the application's own permission check.
pub(crate) fn capture_primary(allow_prompt: bool) -> Result<String> {
    if !capture_permission(
        allow_prompt,
        || CGPreflightScreenCaptureAccess(),
        || CGRequestScreenCaptureAccess(),
    ) {
        return Err(VoloError::PermissionDenied(
            "Allow Volo in System Settings → Privacy & Security → Screen & System Audio Recording; then retry the screenshot".into(),
        ));
    }
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let (tx, rx) = mpsc::sync_channel(1);
    autoreleasepool(|_| {
        catch_native(|| {
            let tx = tx.clone();
            let callback: RcBlock<dyn Fn(*mut SCShareableContent, *mut NSError)> = RcBlock::new(
                move |content: *mut SCShareableContent, error: *mut NSError| {
                    if Instant::now() >= deadline {
                        return;
                    }
                    let outcome = autoreleasepool(|_| {
                        catch_native(|| {
                            if let Some(message) = error_message(error) {
                                return Err(native_error(format!(
                                    "ScreenCaptureKit display lookup failed: {message}"
                                )));
                            }
                            // SAFETY: borrowed shareable content is valid in this callback.
                            let content = unsafe { content.as_ref() }.ok_or_else(|| {
                                native_error("ScreenCaptureKit returned no shareable content")
                            })?;
                            begin_capture(content, tx.clone(), deadline)
                        })
                    });
                    if let Err(error) = outcome {
                        let _ = tx.try_send(Err(error));
                    }
                },
            );
            // SAFETY: callback is copied by the asynchronous API; it owns only
            // its channel sender and deadline, not references to stack data.
            unsafe {
                SCShareableContent::getShareableContentWithCompletionHandler(&callback);
            }
            Ok(())
        })
    })?;
    drop(tx);
    wait_for_capture(rx, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_never_prompts_and_already_granted_never_reprompts() {
        assert!(!capture_permission(
            false,
            || false,
            || panic!("headless prompt")
        ));
        assert!(capture_permission(
            false,
            || true,
            || panic!("unneeded prompt")
        ));
        assert!(capture_permission(
            true,
            || true,
            || panic!("unneeded prompt")
        ));
        assert!(capture_permission(true, || false, || true));
        assert!(!capture_permission(true, || false, || false));
    }

    #[test]
    fn point_to_pixel_dimensions_keep_retina_and_nominal_scale() {
        assert_eq!(pixel_dimensions(1440.0, 900.0, 2.0).unwrap(), (2880, 1800));
        assert_eq!(pixel_dimensions(1920.0, 1080.0, 1.0).unwrap(), (1920, 1080));
        assert_eq!(pixel_dimensions(801.0, 601.0, 1.5).unwrap(), (1202, 902));
        for (w, h, s) in [
            (0.0, 2.0, 1.0),
            (2.0, -1.0, 1.0),
            (1.0, 1.0, 0.0),
            (f64::NAN, 1.0, 1.0),
            (f64::MAX, 1.0, 2.0),
        ] {
            assert!(pixel_dimensions(w, h, s).is_err());
        }
    }

    // Encodes a synthetic 2x3 image; no screen pixels or macOS TCC permission needed.
    #[test]
    fn png_encoder_preserves_dimensions_and_rejects_mismatches() {
        use objc2_foundation::NSData;
        const SAMPLE: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 3,
            8, 6, 0, 0, 0, 185, 234, 222, 129, 0, 0, 0, 27, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 12, 129, 52, 24, 48, 40, 185, 164, 253, 191, 187, 123, 230, 127, 0, 181,
            152, 14, 242, 116, 86, 25, 226, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        autoreleasepool(|_| {
            let bitmap = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(SAMPLE)).unwrap();
            let image = bitmap.CGImage().unwrap();
            assert!(encode_png(&image, (3, 2)).is_err());
            let uri = encode_png(&image, (2, 3)).unwrap();
            let png = base64::engine::general_purpose::STANDARD
                .decode(uri.strip_prefix(PNG_PREFIX).unwrap())
                .unwrap();
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
            let decoded = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(&png)).unwrap();
            assert_eq!((decoded.pixelsWide(), decoded.pixelsHigh()), (2, 3));
        });
    }

    #[test]
    fn callback_deadline_and_disconnection_never_report_success() {
        let (_tx, rx) = mpsc::sync_channel(1);
        assert!(wait_for_capture(rx, Instant::now()).is_err());
        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        assert!(wait_for_capture(rx, Instant::now() + Duration::from_secs(1)).is_err());
        let (tx, rx) = mpsc::sync_channel(1);
        tx.try_send(Err(native_error("capture denied"))).unwrap();
        assert!(wait_for_capture(rx, Instant::now() + Duration::from_secs(1)).is_err());
    }

    // Deliberately not called by CI or by any production command. This probe
    // answers the native API scale/content question before we replace the OS
    // drag selector. It can only run with an explicitly selected test fixture.
    #[test]
    #[ignore = "requires a controlled synthetic desktop fixture and explicit Screen Recording consent"]
    fn native_region_fixture_probe() {
        use objc2_app_kit::NSColorSpace;
        use objc2_foundation::{NSData, NSPoint, NSRect, NSSize};

        let spec = std::env::var("VOLO_REGION_PROBE")
            .expect("set VOLO_REGION_PROBE as documented; do not capture a normal desktop");
        let fields: Vec<&str> = spec.split(',').map(str::trim).collect();
        assert_eq!(
            fields.len(),
            8,
            "expected x,y,w,h,pixel_w,pixel_h,left,right"
        );
        let point = |index: usize| fields[index].parse::<f64>().expect("invalid point");
        let (x, y, w, h) = (point(0), point(1), point(2), point(3));
        assert!([x, y, w, h, x + w, y + h].iter().all(|v| v.is_finite()));
        assert!(w >= 4.0 && h >= 4.0 && w <= 4096.0 && h <= 4096.0);
        let expected = (
            fields[4].parse::<usize>().expect("invalid pixel width"),
            fields[5].parse::<usize>().expect("invalid pixel height"),
        );
        assert!((4..=8192).contains(&expected.0) && (4..=8192).contains(&expected.1));
        let color = |index: usize| match fields[index] {
            "red" => [1.0, 0.0, 0.0],
            "blue" => [0.0, 0.0, 1.0],
            _ => panic!("fixture must use red or blue"),
        };
        let left = color(6);
        let right = color(7);
        assert!(
            CGPreflightScreenCaptureAccess(),
            "Screen Recording must already be authorized for the test process; no prompt or fallback"
        );
        let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let (tx, rx) = mpsc::sync_channel(1);
        autoreleasepool(|_| {
            catch_native(|| {
                let callback: RcBlock<dyn Fn(*mut CGImage, *mut NSError)> =
                    RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
                        if Instant::now() >= deadline {
                            return;
                        }
                        let result = autoreleasepool(|_| {
                            catch_native(|| {
                                if let Some(message) = error_message(error) {
                                    return Err(native_error(message));
                                }
                                // SAFETY: CGImage lives for this callback.
                                let image = unsafe { image.as_ref() }
                                    .ok_or_else(|| native_error("Region returned no image"))?;
                                encode_png(image, expected)
                            })
                        });
                        let _ = tx.try_send(result);
                    });
                // SAFETY: rect is a finite, explicitly chosen global point
                // rectangle. The API copies the async completion handler.
                unsafe {
                    SCScreenshotManager::captureImageInRect_completionHandler(rect, Some(&callback))
                };
                Ok(())
            })
        })
        .unwrap();
        let uri = wait_for_capture(rx, deadline).expect("region capture failed");
        // No file, clipboard, artifact or actual pixel values in logs.
        let png = base64::engine::general_purpose::STANDARD
            .decode(uri.strip_prefix(PNG_PREFIX).unwrap())
            .unwrap();
        autoreleasepool(|_| {
            let bitmap = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(&png)).unwrap();
            assert_eq!(
                (bitmap.pixelsWide(), bitmap.pixelsHigh()),
                (expected.0 as isize, expected.1 as isize)
            );
            // Fixtures are solid colors on the left/right halves; sample well
            // away from seams and window edges. Test both vertical rows.
            let space = NSColorSpace::sRGBColorSpace();
            for (column, wanted) in [(expected.0 / 4, left), (3 * expected.0 / 4, right)] {
                for row in [expected.1 / 4, 3 * expected.1 / 4] {
                    let c = bitmap
                        .colorAtX_y(column as isize, row as isize)
                        .and_then(|c| c.colorUsingColorSpace(&space))
                        .expect("fixture pixel unavailable");
                    let matches = [c.redComponent(), c.greenComponent(), c.blueComponent()]
                        .iter()
                        .zip(wanted)
                        .all(|(a, b)| (*a - b).abs() <= 0.15);
                    assert!(matches, "fixture content mismatch");
                }
            }
        });
        println!(
            "region fixture passed: {}x{} pixels, 4 color checks",
            expected.0, expected.1
        );
    }
}
