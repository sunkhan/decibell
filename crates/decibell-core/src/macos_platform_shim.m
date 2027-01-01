// Apple Silicon macOS platform Objective-C/C shim (ARC).
// Compiled only on macOS (`aarch64-apple-darwin`) by `crates/decibell-core/build.rs`.
//
// Provides:
// 1. Carbon HIToolbox bound-keys-only global hotkeys (NEVER CGEventTap / global key hooks).
// 2. libproc + NSWorkspace + CGWindowListCopyWindowInfo process & visible-window scanner
//    (NEVER reads kCGWindowName — zero Screen Recording TCC prompts).
// 3. Thread-safe .app icon PNG extraction via NSWorkspace + CGBitmapContext + ImageIO.
// 4. Event-driven Spotify & Apple Music media watcher via NSDistributedNotificationCenter +
//    NSWorkspace on a private serial NSOperationQueue with os_unfair_lock + queue-drain teardown.
// 5. CoreGraphics system idle time & screen-lock detection (zero polling).

#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#include <libproc.h>
#include <math.h>
#include <os/lock.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// ── 1. Carbon Bound-Keys-Only Global Hotkeys ────────────────────────────────
//
// Only explicitly bound combos are registered with `RegisterEventHotKey` under
// signature 'DCBL'. Carbon HIToolbox never delivers unbound keystrokes and
// requires zero Accessibility / Input Monitoring permissions.
//
// Threading safety: Carbon HIToolbox is main-thread only, and `cargo test` has
// no running Cocoa runloop. Therefore we NEVER call `dispatch_sync` on the main
// queue: if already on the main thread we apply inline, otherwise we use
// `dispatch_async(dispatch_get_main_queue(), ...)` and report the registration
// outcome asynchronously via `apply_cb`.

static const OSType kDecibellHotKeySignature = 0x4443424Cu; // 'DCBL'

typedef struct DecibellHotkeySpec {
    uint32_t slot_id;
    uint32_t keycode;
    uint32_t modifiers; // Carbon modifier bits: cmdKey (1<<8), shiftKey (1<<9), optionKey (1<<11), controlKey (1<<12)
} DecibellHotkeySpec;

typedef void (*decibell_hotkey_event_cb)(uint32_t slot_id, bool pressed);
typedef void (*decibell_hotkey_apply_cb)(uint64_t generation, const bool *results, size_t count);

static os_unfair_lock g_hk_lock = OS_UNFAIR_LOCK_INIT;
static decibell_hotkey_event_cb g_hk_event_cb = NULL;
static uint64_t g_hk_latest_gen = 0;

// Main-thread-only Carbon HIToolbox state.
static EventHandlerRef g_hk_handler = NULL;
static EventHotKeyRef *g_hk_refs = NULL;
static size_t g_hk_ref_count = 0;

static OSStatus decibell_carbon_hotkey_handler(
    EventHandlerCallRef nextHandler,
    EventRef event,
    void *userData
) {
    (void)nextHandler;
    (void)userData;

    EventHotKeyID hk_id = { 0, 0 };
    OSStatus err = GetEventParameter(
        event,
        kEventParamDirectObject,
        typeEventHotKeyID,
        NULL,
        sizeof(hk_id),
        NULL,
        &hk_id
    );
    if (err != noErr || hk_id.signature != kDecibellHotKeySignature) {
        return eventNotHandledErr;
    }

    UInt32 kind = GetEventKind(event);
    bool pressed = false;
    if (kind == kEventHotKeyPressed) {
        pressed = true;
    } else if (kind == kEventHotKeyReleased) {
        pressed = false;
    } else {
        return eventNotHandledErr;
    }

    decibell_hotkey_event_cb cb = NULL;
    os_unfair_lock_lock(&g_hk_lock);
    cb = g_hk_event_cb;
    os_unfair_lock_unlock(&g_hk_lock);

    if (cb) {
        cb(hk_id.id, pressed);
    }
    return noErr;
}

static void decibell_hotkeys_unregister_all_on_main(void) {
    if (g_hk_refs) {
        for (size_t i = 0; i < g_hk_ref_count; i++) {
            if (g_hk_refs[i]) {
                UnregisterEventHotKey(g_hk_refs[i]);
            }
        }
        free(g_hk_refs);
        g_hk_refs = NULL;
    }
    g_hk_ref_count = 0;
}

static void decibell_hotkeys_apply_on_main(
    uint64_t generation,
    DecibellHotkeySpec *specs,
    size_t count,
    decibell_hotkey_apply_cb apply_cb
) {
    os_unfair_lock_lock(&g_hk_lock);
    bool stale = (generation < g_hk_latest_gen);
    os_unfair_lock_unlock(&g_hk_lock);
    if (stale) {
        free(specs);
        return;
    }

    decibell_hotkeys_unregister_all_on_main();

    if (count == 0) {
        if (g_hk_handler) {
            RemoveEventHandler(g_hk_handler);
            g_hk_handler = NULL;
        }
        free(specs);
        if (apply_cb) {
            apply_cb(generation, NULL, 0);
        }
        return;
    }

    if (!g_hk_handler) {
        EventTypeSpec eventTypes[2] = {
            { kEventClassKeyboard, kEventHotKeyPressed },
            { kEventClassKeyboard, kEventHotKeyReleased },
        };
        OSStatus st = InstallApplicationEventHandler(
            NewEventHandlerUPP(decibell_carbon_hotkey_handler),
            2,
            eventTypes,
            NULL,
            &g_hk_handler
        );
        if (st != noErr) {
            g_hk_handler = NULL;
        }
    }

    bool *results = (bool *)calloc(count, sizeof(bool));
    g_hk_refs = (EventHotKeyRef *)calloc(count, sizeof(EventHotKeyRef));
    if (g_hk_handler && results && g_hk_refs) {
        for (size_t i = 0; i < count; i++) {
            UInt32 carbon_mods = 0;
            if (specs[i].modifiers & (1u << 8))  carbon_mods |= cmdKey;
            if (specs[i].modifiers & (1u << 9))  carbon_mods |= shiftKey;
            if (specs[i].modifiers & (1u << 11)) carbon_mods |= optionKey;
            if (specs[i].modifiers & (1u << 12)) carbon_mods |= controlKey;

            EventHotKeyID hk_id = {
                .signature = kDecibellHotKeySignature,
                .id = specs[i].slot_id,
            };
            EventHotKeyRef ref = NULL;
            OSStatus st = RegisterEventHotKey(
                (UInt32)specs[i].keycode,
                carbon_mods,
                hk_id,
                GetApplicationEventTarget(),
                0,
                &ref
            );
            if (st == noErr && ref != NULL) {
                g_hk_refs[g_hk_ref_count++] = ref;
                results[i] = true;
            } else {
                results[i] = false;
            }
        }
    }

    if (apply_cb) {
        apply_cb(generation, results, results ? count : 0);
    }
    free(results);
    free(specs);
}

void decibell_macos_hotkeys_set(
    uint64_t generation,
    const DecibellHotkeySpec *specs,
    size_t count,
    decibell_hotkey_event_cb event_cb,
    decibell_hotkey_apply_cb apply_cb
) {
    os_unfair_lock_lock(&g_hk_lock);
    g_hk_event_cb = event_cb;
    if (generation > g_hk_latest_gen) {
        g_hk_latest_gen = generation;
    }
    os_unfair_lock_unlock(&g_hk_lock);

    DecibellHotkeySpec *copy = NULL;
    if (count > 0 && specs != NULL) {
        copy = (DecibellHotkeySpec *)malloc(count * sizeof(DecibellHotkeySpec));
        if (copy) {
            memcpy(copy, specs, count * sizeof(DecibellHotkeySpec));
        } else {
            count = 0;
        }
    } else {
        count = 0;
    }

    if ([NSThread isMainThread]) {
        decibell_hotkeys_apply_on_main(generation, copy, count, apply_cb);
    } else {
        dispatch_async(dispatch_get_main_queue(), ^{
            decibell_hotkeys_apply_on_main(generation, copy, count, apply_cb);
        });
    }
}

// ── 2. Process & Visible-Window Scanner ─────────────────────────────────────

typedef void (*decibell_proc_cb)(void *ctx, uint32_t pid, uint64_t start_key);

void decibell_macos_list_user_pids(decibell_proc_cb cb, void *ctx) {
    if (!cb) return;

    int bytes = proc_listpids(PROC_ALL_PIDS, 0, NULL, 0);
    if (bytes <= 0) return;

    size_t cap = (size_t)bytes / sizeof(pid_t) + 64;
    pid_t *pids = (pid_t *)calloc(cap, sizeof(pid_t));
    if (!pids) return;

    int filled = proc_listpids(PROC_ALL_PIDS, 0, pids, (int)(cap * sizeof(pid_t)));
    if (filled <= 0) {
        free(pids);
        return;
    }

    size_t count = (size_t)filled / sizeof(pid_t);
    uid_t my_uid = geteuid();
    for (size_t i = 0; i < count; i++) {
        pid_t pid = pids[i];
        if (pid <= 0) continue;

        struct proc_bsdinfo bsd;
        memset(&bsd, 0, sizeof(bsd));
        int sz = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, PROC_PIDTBSDINFO_SIZE);
        if (sz != (int)PROC_PIDTBSDINFO_SIZE) continue;
        if (bsd.pbi_uid != my_uid) continue;

        uint64_t start_key = ((uint64_t)bsd.pbi_start_tvsec << 20) ^ (uint64_t)bsd.pbi_start_tvusec;
        cb(ctx, (uint32_t)pid, start_key);
    }

    free(pids);
}

size_t decibell_macos_pid_path(uint32_t pid, char *buf, size_t cap) {
    if (!buf || cap == 0 || pid == 0) return 0;

    char pathbuf[PROC_PIDPATHINFO_MAXSIZE];
    int ret = proc_pidpath((int)pid, pathbuf, sizeof(pathbuf));
    if (ret <= 0) {
        buf[0] = '\0';
        return 0;
    }
    size_t len = strlcpy(buf, pathbuf, cap);
    return len < cap ? len : (cap - 1);
}

typedef void (*decibell_visible_app_cb)(
    void *ctx,
    uint32_t pid,
    const char *localized_name,
    bool has_visible_window
);

// Enumerates regular GUI apps and processes owning on-screen layer-0 windows.
// NEVER reads `kCGWindowName` so this triggers zero Screen Recording TCC prompts.
void decibell_macos_list_visible_apps(decibell_visible_app_cb cb, void *ctx) {
    if (!cb) return;
    @autoreleasepool {
        NSMutableSet<NSNumber *> *onScreenPids = [NSMutableSet set];
        CFArrayRef rawList = CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        if (rawList) {
            NSArray *winList = (__bridge_transfer NSArray *)rawList;
            for (id item in winList) {
                if (![item isKindOfClass:[NSDictionary class]]) continue;
                NSDictionary *info = (NSDictionary *)item;

                NSNumber *layerNum = info[(__bridge NSString *)kCGWindowLayer];
                if (!layerNum || layerNum.intValue != 0) continue;

                NSNumber *alphaNum = info[(__bridge NSString *)kCGWindowAlpha];
                if (alphaNum && alphaNum.doubleValue <= 0.0) continue;

                CFDictionaryRef boundsDict =
                    (__bridge CFDictionaryRef)info[(__bridge NSString *)kCGWindowBounds];
                CGRect bounds = CGRectZero;
                if (!boundsDict || !CGRectMakeWithDictionaryRepresentation(boundsDict, &bounds)) {
                    continue;
                }
                if (bounds.size.width < 16.0 || bounds.size.height < 16.0) {
                    continue;
                }

                NSNumber *ownerPid = info[(__bridge NSString *)kCGWindowOwnerPID];
                if (ownerPid && ownerPid.intValue > 0) {
                    [onScreenPids addObject:ownerPid];
                }
            }
        }

        NSMutableSet<NSNumber *> *emitted = [NSMutableSet set];
        NSArray<NSRunningApplication *> *apps = [[NSWorkspace sharedWorkspace] runningApplications];
        for (NSRunningApplication *app in apps) {
            pid_t pid = app.processIdentifier;
            if (pid <= 0) continue;

            NSNumber *pidNum = @(pid);
            BOOL isRegular = (app.activationPolicy == NSApplicationActivationPolicyRegular);
            BOOL hasOnScreen = [onScreenPids containsObject:pidNum];
            if (!isRegular && !hasOnScreen) continue;

            [emitted addObject:pidNum];
            NSString *name = app.localizedName ?: @"";
            cb(ctx, (uint32_t)pid, name.UTF8String, true);
        }

        // Also report non-NSRunningApplication processes (e.g. raw SDL/Vulkan binaries)
        // that currently own an on-screen layer-0 window.
        for (NSNumber *pidNum in onScreenPids) {
            if ([emitted containsObject:pidNum]) continue;
            pid_t pid = (pid_t)pidNum.intValue;
            if (pid > 0) {
                cb(ctx, (uint32_t)pid, "", true);
            }
        }
    }
}

// ── 3. App `.app` Icon PNG Extraction (Thread-Safe) ─────────────────────────

static NSData *render_nsimage_png(NSImage *icon, uint32_t edge) {
    if (!icon || edge == 0) return nil;

    NSRect proposed = NSMakeRect(0, 0, (CGFloat)edge, (CGFloat)edge);
    CGImageRef src = [icon CGImageForProposedRect:&proposed context:nil hints:nil];
    if (!src) return nil;

    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!cs) {
        cs = CGColorSpaceCreateDeviceRGB();
    }
    if (!cs) return nil;

    CGContextRef ctx = CGBitmapContextCreate(
        NULL,
        edge,
        edge,
        8,
        (size_t)edge * 4,
        cs,
        (CGBitmapInfo)kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) return nil;

    CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
    CGRect drawRect = CGRectMake(0, 0, (CGFloat)edge, (CGFloat)edge);
    CGContextClearRect(ctx, drawRect);
    CGContextDrawImage(ctx, drawRect, src);

    CGImageRef scaled = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    if (!scaled) return nil;

    NSMutableData *pngData = [NSMutableData data];
    CGImageDestinationRef dest = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)pngData,
        CFSTR("public.png"),
        1,
        NULL
    );
    if (!dest) {
        CGImageRelease(scaled);
        return nil;
    }
    CGImageDestinationAddImage(dest, scaled, NULL);
    bool ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    CGImageRelease(scaled);

    return (ok && pngData.length > 0) ? pngData : nil;
}

uint8_t *decibell_macos_extract_app_icon_png(
    const char *path_utf8,
    size_t max_bytes,
    size_t *out_len
) {
    if (out_len) *out_len = 0;
    if (!path_utf8 || path_utf8[0] == '\0' || !out_len) return NULL;

    @autoreleasepool {
        NSString *path = [NSString stringWithUTF8String:path_utf8];
        if (!path) return NULL;

        NSImage *icon = [[NSWorkspace sharedWorkspace] iconForFile:path];
        if (!icon) return NULL;

        const uint32_t edges[2] = { 64, 48 };
        for (size_t i = 0; i < 2; i++) {
            NSData *png = render_nsimage_png(icon, edges[i]);
            if (png && png.length > 0 && (max_bytes == 0 || png.length <= max_bytes)) {
                uint8_t *buf = (uint8_t *)malloc(png.length);
                if (!buf) return NULL;
                memcpy(buf, png.bytes, png.length);
                *out_len = png.length;
                return buf;
            }
        }
        return NULL;
    }
}

void decibell_macos_free_bytes(uint8_t *ptr) {
    free(ptr);
}

// ── 4. Event-Driven Now Playing / Media Watcher ─────────────────────────────
//
// Observes public distributed notifications from Spotify and Apple Music/iTunes
// plus `NSWorkspaceDidTerminateApplicationNotification` on a private serial
// `NSOperationQueue` — zero private APIs, zero AppleScript, zero polling.

typedef struct DecibellMediaEvent {
    const char *source_id;
    const char *player_name;
    const char *title;
    const char *artist;
    const char *album;
    bool is_playing;
    double duration_ms;
    double position_secs; // < 0 when unknown
} DecibellMediaEvent;

typedef void (*decibell_media_event_cb)(void *ctx, const DecibellMediaEvent *event);

static NSString *dict_string(NSDictionary *dict, NSString *key) {
    id val = dict[key];
    return [val isKindOfClass:[NSString class]] ? (NSString *)val : @"";
}

@interface DecibellMediaWatcher : NSObject {
@public
    os_unfair_lock _lock;
    BOOL _stopped;
    decibell_media_event_cb _cb;
    void *_ctx;
    NSOperationQueue *_queue;
    id _wsObserver;
}
- (instancetype)initWithCallback:(decibell_media_event_cb)cb ctx:(void *)ctx;
- (void)startObserving;
- (void)stopAndDrain;
@end

@implementation DecibellMediaWatcher

- (instancetype)initWithCallback:(decibell_media_event_cb)cb ctx:(void *)ctx {
    if ((self = [super init])) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _stopped = NO;
        _cb = cb;
        _ctx = ctx;
        _queue = [[NSOperationQueue alloc] init];
        _queue.name = @"com.decibell.media.watcher";
        _queue.maxConcurrentOperationCount = 1;
        _wsObserver = nil;
    }
    return self;
}

- (void)emitEventWithSourceId:(NSString *)sourceId
                   playerName:(NSString *)playerName
                        title:(NSString *)title
                       artist:(NSString *)artist
                        album:(NSString *)album
                    isPlaying:(bool)isPlaying
                   durationMs:(double)durationMs
                 positionSecs:(double)positionSecs {
    DecibellMediaEvent ev = {
        .source_id = sourceId.UTF8String ?: "",
        .player_name = playerName.UTF8String ?: "",
        .title = title.UTF8String ?: "",
        .artist = artist.UTF8String ?: "",
        .album = album.UTF8String ?: "",
        .is_playing = isPlaying,
        .duration_ms = durationMs,
        .position_secs = positionSecs,
    };

    // Hold _lock across checking _stopped and invoking the non-blocking Rust callback so
    // `stopAndDrain` guarantees no callback can ever touch `_ctx` after invalidation.
    os_unfair_lock_lock(&_lock);
    if (!_stopped && _cb && _ctx) {
        _cb(_ctx, &ev);
    }
    os_unfair_lock_unlock(&_lock);
}

- (void)handleDistributedNotification:(NSNotification *)note {
    NSString *name = [note.name copy];
    NSDictionary *info = [note.userInfo copy];
    [_queue addOperationWithBlock:^{
        @autoreleasepool {
            [self processDistributedNotification:name userInfo:info];
        }
    }];
}

- (void)processDistributedNotification:(NSString *)name userInfo:(NSDictionary *)info {
    if (!name) return;

    NSString *sourceId = nil;
    NSString *playerName = nil;
    BOOL isSpotify = NO;

    if ([name isEqualToString:@"com.spotify.client.PlaybackStateChanged"]) {
        sourceId = @"com.spotify.client";
        playerName = @"Spotify";
        isSpotify = YES;
    } else if ([name isEqualToString:@"com.apple.Music.playerInfo"] ||
               [name isEqualToString:@"com.apple.iTunes.playerInfo"]) {
        sourceId = @"com.apple.Music";
        playerName = @"Apple Music";
    } else {
        return;
    }

    NSString *playerState = dict_string(info, @"Player State");
    bool isPlaying = ([playerState caseInsensitiveCompare:@"Playing"] == NSOrderedSame);
    NSString *title = dict_string(info, @"Name");
    NSString *artist = dict_string(info, @"Artist");
    NSString *album = dict_string(info, @"Album");

    double durationMs = 0.0;
    double positionSecs = -1.0;

    if (isSpotify) {
        id durObj = info[@"Duration"];
        if ([durObj respondsToSelector:@selector(doubleValue)]) {
            double raw = [durObj doubleValue];
            if (raw > 0.0 && isfinite(raw)) {
                // Spotify macOS reports Duration in milliseconds (e.g. 240000),
                // though some releases report seconds (< 10000). Normalize to ms.
                durationMs = (raw >= 10000.0) ? raw : (raw * 1000.0);
            }
        }
        id posObj = info[@"Playback Position"];
        if ([posObj respondsToSelector:@selector(doubleValue)]) {
            double raw = [posObj doubleValue];
            if (raw >= 0.0 && isfinite(raw)) {
                positionSecs = raw;
            }
        }
    } else {
        id totalObj = info[@"Total Time"];
        if ([totalObj respondsToSelector:@selector(doubleValue)]) {
            double raw = [totalObj doubleValue];
            if (raw > 0.0 && isfinite(raw)) {
                durationMs = raw;
            }
        }
        id posObj = info[@"Playback Position"];
        if ([posObj respondsToSelector:@selector(doubleValue)]) {
            double raw = [posObj doubleValue];
            if (raw >= 0.0 && isfinite(raw)) {
                positionSecs = raw;
            }
        }
    }

    [self emitEventWithSourceId:sourceId
                     playerName:playerName
                          title:title
                         artist:artist
                          album:album
                      isPlaying:isPlaying
                     durationMs:durationMs
                   positionSecs:positionSecs];
}

- (void)startObserving {
    NSDistributedNotificationCenter *dnc = [NSDistributedNotificationCenter defaultCenter];
    for (NSString *name in @[
        @"com.spotify.client.PlaybackStateChanged",
        @"com.apple.Music.playerInfo",
        @"com.apple.iTunes.playerInfo",
    ]) {
        [dnc addObserver:self
                selector:@selector(handleDistributedNotification:)
                    name:name
                  object:nil
      suspensionBehavior:NSNotificationSuspensionBehaviorDeliverImmediately];
    }

    __weak DecibellMediaWatcher *weakSelf = self;
    NSNotificationCenter *wnc = [[NSWorkspace sharedWorkspace] notificationCenter];
    _wsObserver = [wnc addObserverForName:NSWorkspaceDidTerminateApplicationNotification
                                   object:nil
                                    queue:_queue
                               usingBlock:^(NSNotification *note) {
                                   @autoreleasepool {
                                       DecibellMediaWatcher *strongSelf = weakSelf;
                                       if (!strongSelf) return;
                                       NSRunningApplication *app = note.userInfo[NSWorkspaceApplicationKey];
                                       NSString *bundle = app.bundleIdentifier ?: @"";
                                       if ([bundle caseInsensitiveCompare:@"com.spotify.client"] == NSOrderedSame) {
                                           [strongSelf emitEventWithSourceId:@"com.spotify.client"
                                                                  playerName:@"Spotify"
                                                                       title:@""
                                                                      artist:@""
                                                                       album:@""
                                                                   isPlaying:false
                                                                  durationMs:0.0
                                                                positionSecs:-1.0];
                                       } else if ([bundle caseInsensitiveCompare:@"com.apple.Music"] == NSOrderedSame ||
                                                  [bundle caseInsensitiveCompare:@"com.apple.iTunes"] == NSOrderedSame) {
                                           [strongSelf emitEventWithSourceId:@"com.apple.Music"
                                                                  playerName:@"Apple Music"
                                                                       title:@""
                                                                      artist:@""
                                                                       album:@""
                                                                   isPlaying:false
                                                                  durationMs:0.0
                                                                positionSecs:-1.0];
                                       }
                                   }
                               }];
}

- (void)stopAndDrain {
    // 1. Invalidate under lock so no in-flight or future block can dereference `_ctx`.
    os_unfair_lock_lock(&_lock);
    _stopped = YES;
    _cb = NULL;
    _ctx = NULL;
    os_unfair_lock_unlock(&_lock);

    // 2. Remove observers so no new operations can be enqueued.
    [[NSDistributedNotificationCenter defaultCenter] removeObserver:self];
    if (_wsObserver) {
        [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:_wsObserver];
        _wsObserver = nil;
    }

    // 3. Drain the private serial queue before returning so freeing Rust `ctx` cannot UAF.
    [_queue waitUntilAllOperationsAreFinished];
}

@end

void *decibell_macos_media_watcher_start(decibell_media_event_cb cb, void *ctx) {
    if (!cb || !ctx) return NULL;
    @autoreleasepool {
        DecibellMediaWatcher *watcher = [[DecibellMediaWatcher alloc] initWithCallback:cb ctx:ctx];
        if (!watcher) return NULL;
        [watcher startObserving];
        return (void *)CFBridgingRetain(watcher);
    }
}

void decibell_macos_media_watcher_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        DecibellMediaWatcher *watcher = (__bridge_transfer DecibellMediaWatcher *)handle;
        [watcher stopAndDrain];
    }
}

// ── 5. System Idle & Screen Lock (CoreGraphics, Zero Polling) ───────────────

bool decibell_macos_screen_locked(void) {
    CFDictionaryRef dict = CGSessionCopyCurrentDictionary();
    if (!dict) {
        return false;
    }
    const void *val = CFDictionaryGetValue(dict, CFSTR("CGSSessionScreenIsLocked"));
    bool locked = (val == kCFBooleanTrue);
    CFRelease(dict);
    return locked;
}

double decibell_macos_idle_seconds(void) {
    CFTimeInterval secs = CGEventSourceSecondsSinceLastEventType(
        kCGEventSourceStateCombinedSessionState,
        kCGAnyInputEventType
    );
    if (secs < 0.0 || isnan(secs) || isinf(secs)) {
        return -1.0;
    }
    return (double)secs;
}
