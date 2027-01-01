// Apple Silicon ScreenCaptureKit, TCC, and source-picker Objective-C shim (ARC).
// Compiled only on macOS (`aarch64-apple-darwin`) by `crates/decibell-core/build.rs`.

#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <os/lock.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

// Runtime macOS version check using NSProcessInfo instead of Clang's `@available(...)` so
// linking with `MACOSX_DEPLOYMENT_TARGET=12.3` never requires `libclang_rt.osx.a`'s
// `___isPlatformVersionAtLeast` symbol in rustc links.
static BOOL macos_version_at_least(NSInteger major, NSInteger minor) {
    NSOperatingSystemVersion v = { major, minor, 0 };
    return [[NSProcessInfo processInfo] isOperatingSystemAtLeastVersion:v];
}

// ── TCC Permission Helpers ──────────────────────────────────────────────────

bool decibell_tcc_screen_preflight(void) {
    return CGPreflightScreenCaptureAccess();
}

bool decibell_tcc_screen_request(void) {
    return CGRequestScreenCaptureAccess();
}

// 0 = NotDetermined, 1 = Restricted, 2 = Denied, 3 = Authorized
int32_t decibell_tcc_mic_status(void) {
    return (int32_t)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
}

typedef void (*decibell_mic_cb)(void *ctx, bool granted);

void decibell_tcc_mic_request(decibell_mic_cb cb, void *ctx) {
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                             completionHandler:^(BOOL granted) {
                                 if (cb) {
                                     cb(ctx, granted ? true : false);
                                 }
                             }];
}

// ── Shared Helper: Fetch SCShareableContent Synchronously ───────────────────

static SCShareableContent *fetch_shareable_content(BOOL on_screen_only, NSString **err_out) {
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block SCShareableContent *result = nil;
    __block NSError *block_err = nil;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                               onScreenWindowsOnly:on_screen_only
                                                 completionHandler:^(SCShareableContent *content, NSError *error) {
                                                     result = content;
                                                     block_err = error;
                                                     dispatch_semaphore_signal(sem);
                                                 }];
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC));
    if (dispatch_semaphore_wait(sem, deadline) != 0) {
        if (err_out) {
            *err_out = @"Timed out querying ScreenCaptureKit shareable content";
        }
        return nil;
    }
    if (block_err && err_out) {
        *err_out = block_err.localizedDescription ?: @"ScreenCaptureKit shareable content error";
    }
    return result;
}

static void fit_within(uint32_t sw, uint32_t sh, uint32_t max_w, uint32_t max_h, uint32_t *ow, uint32_t *oh) {
    if (sw == 0 || sh == 0) {
        *ow = 0;
        *oh = 0;
        return;
    }
    double scale_w = (double)max_w / (double)sw;
    double scale_h = (double)max_h / (double)sh;
    double scale = scale_w < scale_h ? scale_w : scale_h;
    if (scale > 1.0) scale = 1.0;
    uint32_t w = (uint32_t)llround((double)sw * scale);
    uint32_t h = (uint32_t)llround((double)sh * scale);
    if (w < 2) w = 2;
    if (h < 2) h = 2;
    *ow = w;
    *oh = h;
}

// Rasterize a CGImage into tightly packed straight-alpha BGRA bytes.
static uint8_t *rasterize_cgimage_bgra(CGImageRef image, uint32_t width, uint32_t height, bool force_opaque) {
    if (!image || width == 0 || height == 0) {
        return NULL;
    }
    size_t row_bytes = (size_t)width * 4;
    uint8_t *buf = (uint8_t *)calloc(height, row_bytes);
    if (!buf) {
        return NULL;
    }
    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGBitmapInfo info = kCGBitmapByteOrder32Little |
                        (force_opaque ? kCGImageAlphaNoneSkipFirst : kCGImageAlphaPremultipliedFirst);
    CGContextRef ctx = CGBitmapContextCreate(buf, width, height, 8, row_bytes, cs, info);
    CGColorSpaceRelease(cs);
    if (!ctx) {
        free(buf);
        return NULL;
    }
    CGContextSetInterpolationQuality(ctx, kCGInterpolationMedium);
    CGContextDrawImage(ctx, CGRectMake(0, 0, width, height), image);
    CGContextRelease(ctx);

    size_t pixels = (size_t)width * (size_t)height;
    if (force_opaque) {
        for (size_t i = 0; i < pixels; i++) {
            buf[i * 4 + 3] = 255;
        }
    } else {
        // Un-premultiply BGRA into straight alpha (clamped to 255 against rounding overshoot).
        for (size_t i = 0; i < pixels; i++) {
            uint8_t a = buf[i * 4 + 3];
            if (a > 0 && a < 255) {
                uint32_t b = ((uint32_t)buf[i * 4 + 0] * 255 + a / 2) / a;
                uint32_t g = ((uint32_t)buf[i * 4 + 1] * 255 + a / 2) / a;
                uint32_t r = ((uint32_t)buf[i * 4 + 2] * 255 + a / 2) / a;
                buf[i * 4 + 0] = (uint8_t)(b > 255 ? 255 : b);
                buf[i * 4 + 1] = (uint8_t)(g > 255 ? 255 : g);
                buf[i * 4 + 2] = (uint8_t)(r > 255 ? 255 : r);
            }
        }
    }
    return buf;
}

// Heap-allocated ARC synchronization box for async SCK screenshot capture so a late completion
// block after semaphore timeout never races with caller stack memory or leaks CGImageRef.
@interface DecibellThumbBox : NSObject {
@public
    os_unfair_lock _lock;
    BOOL _abandoned;
    CGImageRef _image;
}
@end

@implementation DecibellThumbBox
- (instancetype)init {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _abandoned = NO;
        _image = NULL;
    }
    return self;
}
- (void)dealloc {
    if (_image) {
        CGImageRelease(_image);
        _image = NULL;
    }
}
@end

// Heap-allocated ARC synchronization box for async SCK completion handlers.
@interface DecibellCompletionBox : NSObject {
@public
    os_unfair_lock _lock;
    BOOL _ok;
    NSError *_error;
}
@end

@implementation DecibellCompletionBox
- (instancetype)init {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _ok = NO;
        _error = nil;
    }
    return self;
}
@end

static uint8_t *capture_thumbnail_sck(SCContentFilter *filter, uint32_t tw, uint32_t th, bool force_opaque) {
    if (macos_version_at_least(14, 0) && NSClassFromString(@"SCScreenshotManager") != nil) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        cfg.width = tw;
        cfg.height = th;
        cfg.showsCursor = NO;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        DecibellThumbBox *box = [[DecibellThumbBox alloc] init];
        [SCScreenshotManager captureImageWithFilter:filter
                                      configuration:cfg
                                  completionHandler:^(CGImageRef sampleImage, NSError *error) {
                                      os_unfair_lock_lock(&box->_lock);
                                      if (!box->_abandoned && sampleImage && !error) {
                                          box->_image = CGImageRetain(sampleImage);
                                      }
                                      os_unfair_lock_unlock(&box->_lock);
                                      dispatch_semaphore_signal(sem);
                                  }];
#pragma clang diagnostic pop
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
        BOOL signaled = (dispatch_semaphore_wait(sem, deadline) == 0);
        CGImageRef img = NULL;
        os_unfair_lock_lock(&box->_lock);
        if (signaled && box->_image) {
            img = box->_image;
            box->_image = NULL;
        } else {
            box->_abandoned = YES;
        }
        os_unfair_lock_unlock(&box->_lock);
        if (img) {
            uint8_t *bgra = rasterize_cgimage_bgra(img, tw, th, force_opaque);
            CGImageRelease(img);
            return bgra;
        }
    }
    return NULL;
}

static uint8_t *rasterize_app_icon_bgra(pid_t pid, uint32_t size) {
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    NSImage *icon = app.icon;
    if (!icon) {
        return NULL;
    }
    NSRect rect = NSMakeRect(0, 0, size, size);
    CGImageRef cg = [icon CGImageForProposedRect:&rect context:nil hints:nil];
    if (!cg) {
        return NULL;
    }
    return rasterize_cgimage_bgra(cg, size, size, false);
}

// ── Source Picker Listing ───────────────────────────────────────────────────

typedef bool (*decibell_wants_icon_cb)(void *ctx, const char *source_id);
typedef void (*decibell_source_cb)(
    void *ctx,
    const char *id,
    const char *name,
    bool is_screen,
    uint32_t thumb_w,
    uint32_t thumb_h,
    const uint8_t *thumb_bgra,
    uint32_t icon_w,
    uint32_t icon_h,
    const uint8_t *icon_bgra
);

bool decibell_sck_list_sources(
    bool screen_thumbs,
    bool window_thumbs,
    decibell_wants_icon_cb wants_icon,
    decibell_source_cb on_source,
    void *ctx,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        NSString *err = nil;
        SCShareableContent *content = fetch_shareable_content(YES, &err);
        if (!content) {
            if (err_buf && err_cap > 0) {
                const char *msg = err ? err.UTF8String : "ScreenCaptureKit unavailable";
                strlcpy(err_buf, msg, err_cap);
            }
            return false;
        }

        // Thread-safe CoreGraphics display naming (never touch main-thread-only [NSScreen screens]
        // from a background worker thread).
        NSUInteger displayIndex = 0;
        for (SCDisplay *display in content.displays) {
            displayIndex += 1;
            uint32_t did = display.displayID;
            NSString *srcId = [NSString stringWithFormat:@"screen:%u:0", did];
            NSString *name = nil;
            if (CGDisplayIsBuiltin(did)) {
                name = @"Built-in Display";
            } else if (CGDisplayIsMain(did) && content.displays.count > 1) {
                name = [NSString stringWithFormat:@"Display %lu (Main)", (unsigned long)displayIndex];
            } else {
                name = [NSString stringWithFormat:@"Display %lu", (unsigned long)displayIndex];
            }

            uint32_t tw = 0, th = 0;
            uint8_t *thumb = NULL;
            if (screen_thumbs) {
                fit_within((uint32_t)display.width, (uint32_t)display.height, 640, 360, &tw, &th);
                if (tw > 0 && th > 0) {
                    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                                      excludingWindows:@[]];
                    thumb = capture_thumbnail_sck(filter, tw, th, true);
                }
            }

            if (on_source) {
                on_source(ctx, srcId.UTF8String, name.UTF8String, true, tw, th, thumb, 0, 0, NULL);
            }
            if (thumb) {
                free(thumb);
            }
        }

        pid_t ownPid = getpid();
        for (SCWindow *win in content.windows) {
            if (!win.isOnScreen) continue;
            if (win.windowLayer != 0) continue;
            if (win.frame.size.width < 64.0 || win.frame.size.height < 64.0) continue;
            SCRunningApplication *owner = win.owningApplication;
            if (!owner) continue;
            if (owner.processID == ownPid) continue;
            NSString *bundle = owner.bundleIdentifier ?: @"";
            if ([bundle isEqualToString:@"com.apple.WindowServer"] ||
                [bundle isEqualToString:@"com.apple.controlcenter"] ||
                [bundle isEqualToString:@"com.apple.notificationcenterui"] ||
                [bundle isEqualToString:@"com.apple.dock"]) {
                continue;
            }

            NSString *title = win.title ?: @"";
            NSString *appName = owner.applicationName ?: @"";
            NSString *displayName = nil;
            if (title.length > 0 && appName.length > 0 && ![title isEqualToString:appName]) {
                displayName = [NSString stringWithFormat:@"%@ — %@", appName, title];
            } else if (title.length > 0) {
                displayName = title;
            } else if (appName.length > 0) {
                displayName = appName;
            } else {
                continue;
            }

            NSString *srcId = [NSString stringWithFormat:@"window:%u:0", win.windowID];
            uint32_t tw = 0, th = 0;
            uint8_t *thumb = NULL;
            if (window_thumbs) {
                fit_within((uint32_t)win.frame.size.width, (uint32_t)win.frame.size.height, 320, 180, &tw, &th);
                if (tw > 0 && th > 0) {
                    SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:win];
                    thumb = capture_thumbnail_sck(filter, tw, th, false);
                }
            }

            uint32_t iw = 0, ih = 0;
            uint8_t *icon = NULL;
            if (wants_icon && wants_icon(ctx, srcId.UTF8String)) {
                icon = rasterize_app_icon_bgra(owner.processID, 32);
                if (icon) {
                    iw = 32;
                    ih = 32;
                }
            }

            if (on_source) {
                on_source(ctx, srcId.UTF8String, displayName.UTF8String, false, tw, th, thumb, iw, ih, icon);
            }
            if (thumb) free(thumb);
            if (icon) free(icon);
        }
        return true;
    }
}

// ── Audio Application Enumeration ───────────────────────────────────────────

typedef void (*decibell_audio_app_cb)(
    void *ctx,
    const char *bundle_or_name,
    const char *display_name,
    uint32_t pid,
    bool owns_window
);

bool decibell_sck_list_audio_apps(
    uint64_t target_window_id,
    decibell_audio_app_cb on_app,
    void *ctx,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        NSString *err = nil;
        SCShareableContent *content = fetch_shareable_content(NO, &err);
        if (!content) {
            if (err_buf && err_cap > 0) {
                const char *msg = err ? err.UTF8String : "ScreenCaptureKit unavailable";
                strlcpy(err_buf, msg, err_cap);
            }
            return false;
        }

        pid_t windowOwnerPid = 0;
        if (target_window_id != 0) {
            for (SCWindow *win in content.windows) {
                if ((uint64_t)win.windowID == target_window_id && win.owningApplication) {
                    windowOwnerPid = win.owningApplication.processID;
                    break;
                }
            }
        }

        pid_t ownPid = getpid();
        for (SCRunningApplication *app in content.applications) {
            if (app.processID == ownPid || app.processID <= 0) continue;
            NSString *name = app.applicationName ?: @"";
            NSString *bundle = app.bundleIdentifier ?: @"";
            if (name.length == 0 && bundle.length == 0) continue;
            // Filter out non-UI macOS system daemons unless they own the target window.
            NSRunningApplication *nsApp =
                [NSRunningApplication runningApplicationWithProcessIdentifier:app.processID];
            if (nsApp && nsApp.activationPolicy != NSApplicationActivationPolicyRegular &&
                app.processID != windowOwnerPid) {
                continue;
            }
            NSString *ident = bundle.length > 0 ? bundle : name;
            NSString *label = name.length > 0 ? name : bundle;
            if (on_app) {
                on_app(
                    ctx,
                    ident.UTF8String,
                    label.UTF8String,
                    (uint32_t)app.processID,
                    windowOwnerPid != 0 && app.processID == windowOwnerPid
                );
            }
        }
        return true;
    }
}

// ── Zero-Copy Video Capture Stream ──────────────────────────────────────────

typedef void (*decibell_video_frame_cb)(
    void *ctx,
    CVPixelBufferRef pixel_buffer_retained,
    uint32_t width,
    uint32_t height,
    uint64_t timestamp_us
);
typedef void (*decibell_stream_stop_cb)(void *ctx, bool is_source_gone, const char *reason);

@interface DecibellSckVideoDelegate : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    os_unfair_lock _lock;
    decibell_video_frame_cb _frameCb;
    decibell_stream_stop_cb _stopCb;
    void *_ctx;
    BOOL _stopped;
}
- (instancetype)initWithFrameCb:(decibell_video_frame_cb)frameCb
                         stopCb:(decibell_stream_stop_cb)stopCb
                            ctx:(void *)ctx;
- (void)invalidate;
@end

@implementation DecibellSckVideoDelegate

- (instancetype)initWithFrameCb:(decibell_video_frame_cb)frameCb
                         stopCb:(decibell_stream_stop_cb)stopCb
                            ctx:(void *)ctx {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _frameCb = frameCb;
        _stopCb = stopCb;
        _ctx = ctx;
        _stopped = NO;
    }
    return self;
}

- (void)invalidate {
    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    _ctx = NULL;
    _frameCb = NULL;
    _stopCb = NULL;
    os_unfair_lock_unlock(&_lock);
}

- (void)stream:(SCStream *)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen) {
        return;
    }
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            NSNumber *status = (__bridge NSNumber *)CFDictionaryGetValue(
                dict, (__bridge const void *)SCStreamFrameInfoStatus);
            if (status && status.integerValue != SCFrameStatusComplete) {
                return;
            }
        }
    }
    CVImageBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pb) {
        return;
    }
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    uint64_t ts_us = 0;
    if (CMTIME_IS_VALID(pts) && pts.timescale > 0 && pts.value > 0) {
        ts_us = (uint64_t)(((double)pts.value / (double)pts.timescale) * 1e6);
    }
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(pb);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0) {
        return;
    }
    // Hold _lock across checking _stopped and invoking the non-blocking Rust callback so
    // `invalidate` guarantees no callback can ever touch `ctx` after returning.
    os_unfair_lock_lock(&_lock);
    if (!_stopped && _frameCb && _ctx) {
        CFRetain(pb);
        _frameCb(_ctx, pb, w, h, ts_us);
    }
    os_unfair_lock_unlock(&_lock);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    // SCStreamErrorUserStopped (-3817), closed source (-3815), or system stopped (-3821).
    bool source_gone = (error == nil) || (error.code == -3817) || (error.code == -3815) || (error.code == -3821);
    const char *msg = error ? (error.localizedDescription.UTF8String ?: "Screen capture stopped")
                            : "Screen capture stopped";
    os_unfair_lock_lock(&_lock);
    if (!_stopped) {
        _stopped = YES;
        if (_stopCb && _ctx) {
            _stopCb(_ctx, source_gone, msg);
        }
    }
    os_unfair_lock_unlock(&_lock);
}

@end

typedef struct DecibellSckVideoHandle {
    SCStream *stream;
    DecibellSckVideoDelegate *delegate;
    dispatch_queue_t queue;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    bool include_cursor;
} DecibellSckVideoHandle;

DecibellSckVideoHandle *decibell_sck_video_start(
    bool is_window,
    uint64_t target_id,
    uint32_t req_width,
    uint32_t req_height,
    uint32_t fps,
    bool include_cursor,
    decibell_video_frame_cb frame_cb,
    decibell_stream_stop_cb stop_cb,
    void *ctx,
    uint32_t *out_width,
    uint32_t *out_height,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        NSString *err = nil;
        SCShareableContent *content = fetch_shareable_content(NO, &err);
        if (!content) {
            if (err_buf && err_cap > 0) {
                strlcpy(err_buf, err ? err.UTF8String : "ScreenCaptureKit unavailable", err_cap);
            }
            return NULL;
        }

        SCContentFilter *filter = nil;
        uint32_t native_w = 0, native_h = 0;
        if (is_window) {
            SCWindow *found = nil;
            for (SCWindow *w in content.windows) {
                if ((uint64_t)w.windowID == target_id) {
                    found = w;
                    break;
                }
            }
            if (!found) {
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, "Selected window is no longer available", err_cap);
                }
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:found];
            CGFloat scale = 2.0;
            if (macos_version_at_least(14, 0) && [filter respondsToSelector:@selector(pointPixelScale)]) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
                scale = filter.pointPixelScale > 0 ? filter.pointPixelScale : 2.0;
#pragma clang diagnostic pop
            }
            native_w = (uint32_t)llround(found.frame.size.width * scale);
            native_h = (uint32_t)llround(found.frame.size.height * scale);
        } else {
            SCDisplay *found = nil;
            for (SCDisplay *d in content.displays) {
                if ((uint64_t)d.displayID == target_id) {
                    found = d;
                    break;
                }
            }
            if (!found && content.displays.count > 0) {
                found = content.displays.firstObject;
            }
            if (!found) {
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, "No display available for ScreenCaptureKit", err_cap);
                }
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDisplay:found excludingWindows:@[]];
            CGFloat scale = 1.0;
            if (macos_version_at_least(14, 0) && [filter respondsToSelector:@selector(pointPixelScale)]) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
                scale = filter.pointPixelScale > 0 ? filter.pointPixelScale : 1.0;
#pragma clang diagnostic pop
            }
            native_w = (uint32_t)llround((double)found.width * scale);
            native_h = (uint32_t)llround((double)found.height * scale);
        }

        uint32_t w = req_width > 0 ? req_width : native_w;
        uint32_t h = req_height > 0 ? req_height : native_h;
        w = (w & ~1u);
        h = (h & ~1u);
        if (w < 64) w = 64;
        if (h < 64) h = 64;
        if (fps < 1) fps = 30;

        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        cfg.width = w;
        cfg.height = h;
        cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        cfg.showsCursor = include_cursor ? YES : NO;
        cfg.queueDepth = 3;
        cfg.scalesToFit = YES;

        DecibellSckVideoDelegate *delegate = [[DecibellSckVideoDelegate alloc] initWithFrameCb:frame_cb
                                                                                        stopCb:stop_cb
                                                                                           ctx:ctx];

        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
        dispatch_queue_t queue = dispatch_queue_create("com.decibell.sck.video", attr);

        SCStream *stream = [[SCStream alloc] initWithFilter:filter
                                              configuration:cfg
                                                   delegate:delegate];
        NSError *addErr = nil;
        if (![stream addStreamOutput:delegate
                                type:SCStreamOutputTypeScreen
                  sampleHandlerQueue:queue
                               error:&addErr]) {
            [delegate invalidate];
            if (err_buf && err_cap > 0) {
                strlcpy(err_buf, addErr.localizedDescription.UTF8String ?: "addStreamOutput failed", err_cap);
            }
            return NULL;
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        DecibellCompletionBox *box = [[DecibellCompletionBox alloc] init];
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            os_unfair_lock_lock(&box->_lock);
            box->_ok = (error == nil);
            box->_error = error;
            os_unfair_lock_unlock(&box->_lock);
            dispatch_semaphore_signal(sem);
        }];
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC));
        if (dispatch_semaphore_wait(sem, deadline) != 0) {
            [delegate invalidate];
            NSError *rmErr = nil;
            [stream removeStreamOutput:delegate type:SCStreamOutputTypeScreen error:&rmErr];
            [stream stopCaptureWithCompletionHandler:nil];
            if (err_buf && err_cap > 0) {
                strlcpy(err_buf, "Timed out starting ScreenCaptureKit video capture", err_cap);
            }
            return NULL;
        }
        os_unfair_lock_lock(&box->_lock);
        NSError *startErr = box->_error;
        os_unfair_lock_unlock(&box->_lock);
        if (startErr) {
            [delegate invalidate];
            NSError *rmErr = nil;
            [stream removeStreamOutput:delegate type:SCStreamOutputTypeScreen error:&rmErr];
            if (err_buf && err_cap > 0) {
                strlcpy(err_buf, startErr.localizedDescription.UTF8String ?: "startCapture failed", err_cap);
            }
            return NULL;
        }

        DecibellSckVideoHandle *handle = (DecibellSckVideoHandle *)calloc(1, sizeof(DecibellSckVideoHandle));
        handle->stream = stream;
        handle->delegate = delegate;
        handle->queue = queue;
        handle->width = w;
        handle->height = h;
        handle->fps = fps;
        handle->include_cursor = include_cursor;
        if (out_width) *out_width = native_w > 0 ? native_w : w;
        if (out_height) *out_height = native_h > 0 ? native_h : h;
        return handle;
    }
}

bool decibell_sck_video_update_config(
    DecibellSckVideoHandle *handle,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    bool include_cursor
) {
    if (!handle || !handle->stream) return false;
    @autoreleasepool {
        width = (width & ~1u);
        height = (height & ~1u);
        if (width < 64) width = handle->width;
        if (height < 64) height = handle->height;
        if (fps < 1) fps = handle->fps;

        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        cfg.width = width;
        cfg.height = height;
        cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        cfg.showsCursor = include_cursor ? YES : NO;
        cfg.queueDepth = 3;
        cfg.scalesToFit = YES;

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        DecibellCompletionBox *box = [[DecibellCompletionBox alloc] init];
        [handle->stream updateConfiguration:cfg
                          completionHandler:^(NSError *error) {
                              os_unfair_lock_lock(&box->_lock);
                              box->_ok = (error == nil);
                              os_unfair_lock_unlock(&box->_lock);
                              dispatch_semaphore_signal(sem);
                          }];
        BOOL signaled = (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC))) == 0);
        BOOL ok = NO;
        if (signaled) {
            os_unfair_lock_lock(&box->_lock);
            ok = box->_ok;
            os_unfair_lock_unlock(&box->_lock);
        }
        if (ok) {
            handle->width = width;
            handle->height = height;
            handle->fps = fps;
            handle->include_cursor = include_cursor;
        }
        return ok ? true : false;
    }
}

void decibell_sck_video_stop(DecibellSckVideoHandle *handle) {
    if (!handle) return;
    @autoreleasepool {
        // Invalidate first under _lock so neither SCStreamOutput nor SCStreamDelegate can touch
        // `ctx` even if stopCaptureWithCompletionHandler times out or didStopWithError races.
        [handle->delegate invalidate];
        if (handle->stream) {
            NSError *rmErr = nil;
            [handle->stream removeStreamOutput:handle->delegate
                                          type:SCStreamOutputTypeScreen
                                         error:&rmErr];
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [handle->stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                dispatch_semaphore_signal(sem);
            }];
            dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
            if (handle->queue) {
                dispatch_sync(handle->queue, ^{});
            }
        }
        handle->stream = nil;
        handle->delegate = nil;
        handle->queue = nil;
        free(handle);
    }
}

// ── Dedicated Stream Audio Capture (SCStreamOutputTypeAudio, 48 kHz Stereo) ─

typedef void (*decibell_audio_pcm_cb)(
    void *ctx,
    const float *interleaved_stereo,
    size_t sample_count,
    uint32_t sample_rate
);

@interface DecibellSckAudioDelegate : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    os_unfair_lock _lock;
    decibell_audio_pcm_cb _audioCb;
    void *_ctx;
    BOOL _stopped;
}
- (instancetype)initWithAudioCb:(decibell_audio_pcm_cb)audioCb ctx:(void *)ctx;
- (void)invalidate;
@end

@implementation DecibellSckAudioDelegate

- (instancetype)initWithAudioCb:(decibell_audio_pcm_cb)audioCb ctx:(void *)ctx {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _audioCb = audioCb;
        _ctx = ctx;
        _stopped = NO;
    }
    return self;
}

- (void)invalidate {
    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    _ctx = NULL;
    _audioCb = NULL;
    os_unfair_lock_unlock(&_lock);
}

- (void)stream:(SCStream *)stream
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeAudio) {
        return;
    }
    if (!CMSampleBufferIsValid(sampleBuffer) || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (!fmt) return;
    const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt);
    if (!asbd) return;
    // Validate 32-bit float linear PCM before casting buffer pointers to `const float *`.
    if (asbd->mFormatID != kAudioFormatLinearPCM ||
        (asbd->mFormatFlags & kAudioFormatFlagIsFloat) == 0 ||
        asbd->mBitsPerChannel != 32) {
        return;
    }
    uint32_t sampleRate = (uint32_t)llround(asbd->mSampleRate);
    if (sampleRate == 0) sampleRate = 48000;
    CMItemCount frames = CMSampleBufferGetNumSamples(sampleBuffer);
    if (frames <= 0) return;

    // Query required AudioBufferList size (non-interleaved stereo uses 2 AudioBuffers).
    size_t ablSize = 0;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, &ablSize, NULL, 0, NULL, NULL, 0, NULL);
    if (st != noErr || ablSize == 0) return;

    _Alignas(AudioBufferList) uint8_t stackBuf[256];
    AudioBufferList *abl = ablSize <= sizeof(stackBuf)
                               ? (AudioBufferList *)stackBuf
                               : (AudioBufferList *)malloc(ablSize);
    if (!abl) return;
    CMBlockBufferRef blockBuf = NULL;
    st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        ablSize,
        NULL,
        NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &blockBuf
    );
    if (st == noErr && abl->mNumberBuffers > 0) {
        BOOL isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
        size_t outCount = (size_t)frames * 2;
        float stackPcm[4096];
        float *out = outCount <= 4096 ? stackPcm : (float *)malloc(outCount * sizeof(float));
        if (out) {
            const float *emitPtr = NULL;
            size_t emitCount = 0;
            if (isNonInterleaved && abl->mNumberBuffers >= 2) {
                const float *l = (const float *)abl->mBuffers[0].mData;
                const float *r = (const float *)abl->mBuffers[1].mData;
                size_t lMax = abl->mBuffers[0].mDataByteSize / sizeof(float);
                size_t rMax = abl->mBuffers[1].mDataByteSize / sizeof(float);
                size_t n = (size_t)frames;
                if (n > lMax) n = lMax;
                if (n > rMax) n = rMax;
                if (l && r && n > 0) {
                    for (size_t i = 0; i < n; i++) {
                        out[i * 2] = l[i];
                        out[i * 2 + 1] = r[i];
                    }
                    emitPtr = out;
                    emitCount = n * 2;
                }
            } else if (isNonInterleaved && abl->mNumberBuffers == 1) {
                const float *m = (const float *)abl->mBuffers[0].mData;
                size_t mMax = abl->mBuffers[0].mDataByteSize / sizeof(float);
                size_t n = (size_t)frames;
                if (n > mMax) n = mMax;
                if (m && n > 0) {
                    for (size_t i = 0; i < n; i++) {
                        out[i * 2] = m[i];
                        out[i * 2 + 1] = m[i];
                    }
                    emitPtr = out;
                    emitCount = n * 2;
                }
            } else {
                // Interleaved float32.
                const float *src = (const float *)abl->mBuffers[0].mData;
                uint32_t ch = asbd->mChannelsPerFrame;
                size_t srcFloats = abl->mBuffers[0].mDataByteSize / sizeof(float);
                if (src && ch >= 2 && srcFloats >= (size_t)frames * ch) {
                    if (ch == 2) {
                        emitPtr = src;
                        emitCount = (size_t)frames * 2;
                    } else {
                        for (size_t i = 0; i < (size_t)frames; i++) {
                            out[i * 2] = src[i * ch];
                            out[i * 2 + 1] = src[i * ch + 1];
                        }
                        emitPtr = out;
                        emitCount = (size_t)frames * 2;
                    }
                } else if (src && ch == 1 && srcFloats >= (size_t)frames) {
                    for (size_t i = 0; i < (size_t)frames; i++) {
                        out[i * 2] = src[i];
                        out[i * 2 + 1] = src[i];
                    }
                    emitPtr = out;
                    emitCount = (size_t)frames * 2;
                }
            }
            if (emitPtr && emitCount > 0) {
                os_unfair_lock_lock(&_lock);
                if (!_stopped && _audioCb && _ctx) {
                    _audioCb(_ctx, emitPtr, emitCount, sampleRate);
                }
                os_unfair_lock_unlock(&_lock);
            }
            if (out != stackPcm) free(out);
        }
    }
    if (blockBuf) CFRelease(blockBuf);
    if ((uint8_t *)abl != stackBuf) free(abl);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    os_unfair_lock_unlock(&_lock);
}

@end

// mode: 0 = All, 1 = Selected, 2 = AllExcept
static SCContentFilter *build_audio_filter(
    SCShareableContent *content,
    int32_t mode,
    const char *const *app_ids,
    size_t app_count
) {
    SCDisplay *display = content.displays.firstObject;
    if (!display) return nil;

    NSMutableSet<NSString *> *wanted = [NSMutableSet setWithCapacity:app_count];
    for (size_t i = 0; i < app_count; i++) {
        if (app_ids[i]) {
            NSString *s = [NSString stringWithUTF8String:app_ids[i]];
            if (s.length > 0) [wanted addObject:s.lowercaseString];
        }
    }

    pid_t ownPid = getpid();
    NSMutableArray<SCRunningApplication *> *matched = [NSMutableArray array];
    NSMutableArray<SCRunningApplication *> *ownApps = [NSMutableArray array];
    for (SCRunningApplication *app in content.applications) {
        if (app.processID == ownPid) {
            [ownApps addObject:app];
            continue;
        }
        NSString *bundle = (app.bundleIdentifier ?: @"").lowercaseString;
        NSString *name = (app.applicationName ?: @"").lowercaseString;
        if ([wanted containsObject:bundle] || [wanted containsObject:name]) {
            [matched addObject:app];
        }
    }

    if (mode == 1) {
        // Selected apps only (never our own process).
        return [[SCContentFilter alloc] initWithDisplay:display
                                  includingApplications:matched
                                       exceptingWindows:@[]];
    } else if (mode == 2) {
        // All except selected + own process.
        NSMutableArray<SCRunningApplication *> *excluded = [NSMutableArray arrayWithArray:ownApps];
        [excluded addObjectsFromArray:matched];
        return [[SCContentFilter alloc] initWithDisplay:display
                                  excludingApplications:excluded
                                       exceptingWindows:@[]];
    } else {
        // All system audio except own process.
        return [[SCContentFilter alloc] initWithDisplay:display
                                  excludingApplications:ownApps
                                       exceptingWindows:@[]];
    }
}

typedef struct DecibellSckAudioHandle {
    SCStream *stream;
    DecibellSckAudioDelegate *delegate;
    dispatch_queue_t queue;
} DecibellSckAudioHandle;

DecibellSckAudioHandle *decibell_sck_audio_start(
    int32_t mode,
    const char *const *app_ids,
    size_t app_count,
    decibell_audio_pcm_cb audio_cb,
    void *ctx,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (macos_version_at_least(13, 0)) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
            NSString *err = nil;
            SCShareableContent *content = fetch_shareable_content(NO, &err);
            if (!content) {
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, err ? err.UTF8String : "ScreenCaptureKit unavailable", err_cap);
                }
                return NULL;
            }
            SCContentFilter *filter = build_audio_filter(content, mode, app_ids, app_count);
            if (!filter) {
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, "No display available for ScreenCaptureKit audio capture", err_cap);
                }
                return NULL;
            }

            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            // Minimal dummy video config; we only attach SCStreamOutputTypeAudio.
            cfg.width = 2;
            cfg.height = 2;
            cfg.minimumFrameInterval = CMTimeMake(1, 1);
            cfg.showsCursor = NO;
            cfg.capturesAudio = YES;
            cfg.excludesCurrentProcessAudio = YES;
            cfg.sampleRate = 48000;
            cfg.channelCount = 2;

            DecibellSckAudioDelegate *delegate = [[DecibellSckAudioDelegate alloc] initWithAudioCb:audio_cb ctx:ctx];

            dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
            dispatch_queue_t queue = dispatch_queue_create("com.decibell.sck.audio", attr);

            SCStream *stream = [[SCStream alloc] initWithFilter:filter
                                                  configuration:cfg
                                                       delegate:delegate];
            NSError *addErr = nil;
            if (![stream addStreamOutput:delegate
                                    type:SCStreamOutputTypeAudio
                      sampleHandlerQueue:queue
                                   error:&addErr]) {
                [delegate invalidate];
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, addErr.localizedDescription.UTF8String ?: "addStreamOutput(Audio) failed", err_cap);
                }
                return NULL;
            }

            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            DecibellCompletionBox *box = [[DecibellCompletionBox alloc] init];
            [stream startCaptureWithCompletionHandler:^(NSError *error) {
                os_unfair_lock_lock(&box->_lock);
                box->_ok = (error == nil);
                box->_error = error;
                os_unfair_lock_unlock(&box->_lock);
                dispatch_semaphore_signal(sem);
            }];
            dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(sem, deadline) != 0) {
                [delegate invalidate];
                NSError *rmErr = nil;
                [stream removeStreamOutput:delegate type:SCStreamOutputTypeAudio error:&rmErr];
                [stream stopCaptureWithCompletionHandler:nil];
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, "Timed out starting ScreenCaptureKit audio capture", err_cap);
                }
                return NULL;
            }
            os_unfair_lock_lock(&box->_lock);
            NSError *startErr = box->_error;
            os_unfair_lock_unlock(&box->_lock);
            if (startErr) {
                [delegate invalidate];
                NSError *rmErr = nil;
                [stream removeStreamOutput:delegate type:SCStreamOutputTypeAudio error:&rmErr];
                if (err_buf && err_cap > 0) {
                    strlcpy(err_buf, startErr.localizedDescription.UTF8String ?: "startCapture(Audio) failed", err_cap);
                }
                return NULL;
            }

            DecibellSckAudioHandle *handle = (DecibellSckAudioHandle *)calloc(1, sizeof(DecibellSckAudioHandle));
            handle->stream = stream;
            handle->delegate = delegate;
            handle->queue = queue;
            return handle;
#pragma clang diagnostic pop
        } else {
            if (err_buf && err_cap > 0) {
                strlcpy(err_buf, "System audio capture requires macOS 13.0 or later", err_cap);
            }
            return NULL;
        }
    }
}

bool decibell_sck_audio_set_filter(
    DecibellSckAudioHandle *handle,
    int32_t mode,
    const char *const *app_ids,
    size_t app_count
) {
    if (!handle || !handle->stream) return false;
    @autoreleasepool {
        SCShareableContent *content = fetch_shareable_content(NO, nil);
        if (!content) return false;
        SCContentFilter *filter = build_audio_filter(content, mode, app_ids, app_count);
        if (!filter) return false;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        DecibellCompletionBox *box = [[DecibellCompletionBox alloc] init];
        [handle->stream updateContentFilter:filter
                          completionHandler:^(NSError *error) {
                              os_unfair_lock_lock(&box->_lock);
                              box->_ok = (error == nil);
                              os_unfair_lock_unlock(&box->_lock);
                              dispatch_semaphore_signal(sem);
                          }];
        BOOL signaled = (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC))) == 0);
        BOOL ok = NO;
        if (signaled) {
            os_unfair_lock_lock(&box->_lock);
            ok = box->_ok;
            os_unfair_lock_unlock(&box->_lock);
        }
        return ok ? true : false;
    }
}

void decibell_sck_audio_stop(DecibellSckAudioHandle *handle) {
    if (!handle) return;
    @autoreleasepool {
        [handle->delegate invalidate];
        if (handle->stream) {
            NSError *rmErr = nil;
            [handle->stream removeStreamOutput:handle->delegate
                                          type:SCStreamOutputTypeAudio
                                         error:&rmErr];
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [handle->stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                dispatch_semaphore_signal(sem);
            }];
            dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
            if (handle->queue) {
                dispatch_sync(handle->queue, ^{});
            }
        }
        handle->stream = nil;
        handle->delegate = nil;
        handle->queue = nil;
        free(handle);
    }
}
