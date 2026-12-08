#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <net/if.h>
#include <stdbool.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

typedef void (*GliffTrayActionFn)(int32_t action, void *ctx);

enum {
    GLIFF_TRAY_SHOW_WINDOW = 1,
    GLIFF_TRAY_NEW_WINDOW = 2,
    GLIFF_TRAY_STOP_CONTROL = 3,
    GLIFF_TRAY_QUIT = 4,
    GLIFF_TRAY_TOGGLE_AWDL = 5,
};

static NSString *const kGliffShowWindowNotification = @"com.omacom.gliff.showWindow";

@interface GliffTrayTarget : NSObject
@property (nonatomic, assign) GliffTrayActionFn callback;
@property (nonatomic, assign) void *ctx;
@end

@implementation GliffTrayTarget
- (void)onMenuItem:(NSMenuItem *)sender {
    if (self.callback != NULL) {
        self.callback((int32_t)sender.tag, self.ctx);
    }
}

- (void)onShowWindowNotification:(NSNotification *)note {
    (void)note;
    if (self.callback != NULL) {
        self.callback(GLIFF_TRAY_SHOW_WINDOW, self.ctx);
    }
}
@end

static NSStatusItem *g_status_item = nil;
static GliffTrayTarget *g_tray_target = nil;
static NSMenuItem *g_awdl_menu_item = nil;
static id<NSObject> g_tray_activity = nil;

bool gliff_awdl0_is_up(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return false;
    }
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "awdl0", IFNAMSIZ - 1);
    bool up = false;
    if (ioctl(fd, SIOCGIFFLAGS, &ifr) == 0) {
        up = (ifr.ifr_flags & IFF_UP) != 0;
    }
    close(fd);
    return up;
}

void *gliff_begin_latency_critical_activity(void) {
    @autoreleasepool {
        NSActivityOptions opts =
            NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical;
        id<NSObject> token = [[NSProcessInfo processInfo]
            beginActivityWithOptions:opts
                              reason:@"Active Gliff remote control session"];
        return token ? (void *)CFBridgingRetain(token) : NULL;
    }
}

void gliff_end_latency_critical_activity(void *token) {
    if (token == NULL) {
        return;
    }
    @autoreleasepool {
        id<NSObject> obj = CFBridgingRelease(token);
        if (obj != nil) {
            [[NSProcessInfo processInfo] endActivity:obj];
        }
    }
}

static NSImage *gliff_make_tray_icon(void) {
    NSImage *img = [NSImage imageWithSize:NSMakeSize(18.0, 18.0)
                                  flipped:NO
                           drawingHandler:^BOOL(NSRect dstRect) {
        (void)dstRect;
        [[NSColor blackColor] setStroke];
        [[NSColor blackColor] setFill];

        // Crisp pointer-arrow inside rounded frame so the minimized client tray
        // icon is visually distinct from GliffOSX's server icon.
        NSBezierPath *frame = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(2.0, 2.5, 14.0, 13.0)
                                                              xRadius:2.5
                                                              yRadius:2.5];
        [frame setLineWidth:1.5];
        [frame stroke];

        NSBezierPath *arrow = [NSBezierPath bezierPath];
        [arrow moveToPoint:NSMakePoint(6.5, 13.0)];
        [arrow lineToPoint:NSMakePoint(6.5, 5.5)];
        [arrow lineToPoint:NSMakePoint(9.0, 7.8)];
        [arrow lineToPoint:NSMakePoint(12.2, 7.8)];
        [arrow closePath];
        [arrow fill];

        return YES;
    }];
    [img setTemplate:YES];
    return img;
}

bool gliff_tray_show(
    const char *status_utf8,
    bool low_latency_wifi,
    GliffTrayActionFn on_action,
    void *ctx
) {
    @autoreleasepool {
        if (g_tray_target != nil) {
            [[NSDistributedNotificationCenter defaultCenter] removeObserver:g_tray_target];
            g_tray_target = nil;
        }
        if (g_status_item != nil) {
            [[NSStatusBar systemStatusBar] removeStatusItem:g_status_item];
            g_status_item = nil;
        }

        NSStatusItem *item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
        if (item == nil) {
            return false;
        }

        GliffTrayTarget *target = [[GliffTrayTarget alloc] init];
        target.callback = on_action;
        target.ctx = ctx;

        NSString *statusTitle = @"Gliff — Running in background";
        if (status_utf8 != NULL) {
            NSString *parsed = [NSString stringWithUTF8String:status_utf8];
            if (parsed != nil && parsed.length > 0) {
                statusTitle = parsed;
            }
        }

        NSStatusBarButton *button = item.button;
        if (button != nil) {
            button.image = gliff_make_tray_icon();
            button.imagePosition = NSImageOnly;
            button.toolTip = statusTitle;
        }

        NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Gliff"];
        [menu setAutoenablesItems:NO];

        NSMenuItem *headerItem = [[NSMenuItem alloc] initWithTitle:statusTitle action:nil keyEquivalent:@""];
        headerItem.enabled = NO;
        [menu addItem:headerItem];
        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *showItem = [[NSMenuItem alloc] initWithTitle:@"Show Window"
                                                          action:@selector(onMenuItem:)
                                                   keyEquivalent:@""];
        showItem.target = target;
        showItem.tag = GLIFF_TRAY_SHOW_WINDOW;
        [menu addItem:showItem];

        NSMenuItem *newWinItem = [[NSMenuItem alloc] initWithTitle:@"New Window"
                                                            action:@selector(onMenuItem:)
                                                     keyEquivalent:@""];
        newWinItem.target = target;
        newWinItem.tag = GLIFF_TRAY_NEW_WINDOW;
        [menu addItem:newWinItem];

        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *awdlItem = [[NSMenuItem alloc] initWithTitle:@"Low-Latency Wi-Fi (Pause AWDL)"
                                                          action:@selector(onMenuItem:)
                                                   keyEquivalent:@""];
        awdlItem.target = target;
        awdlItem.tag = GLIFF_TRAY_TOGGLE_AWDL;
        awdlItem.state = low_latency_wifi ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:awdlItem];
        g_awdl_menu_item = awdlItem;

        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *stopItem = [[NSMenuItem alloc] initWithTitle:@"Stop Control & Show Window"
                                                          action:@selector(onMenuItem:)
                                                   keyEquivalent:@""];
        stopItem.target = target;
        stopItem.tag = GLIFF_TRAY_STOP_CONTROL;
        [menu addItem:stopItem];

        NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit Gliff"
                                                          action:@selector(onMenuItem:)
                                                   keyEquivalent:@""];
        quitItem.target = target;
        quitItem.tag = GLIFF_TRAY_QUIT;
        [menu addItem:quitItem];

        item.menu = menu;

        // Also listen for GliffOSX's "Show Gliff Window" distributed notification
        // so recovering the hidden window works from either menu bar icon.
        [[NSDistributedNotificationCenter defaultCenter]
            addObserver:target
               selector:@selector(onShowWindowNotification:)
                   name:kGliffShowWindowNotification
                 object:nil];

        g_status_item = item;
        g_tray_target = target;

        if (NSApp != nil) {
            [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        }
        if (g_tray_activity == nil) {
            NSActivityOptions opts =
                NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical;
            g_tray_activity = [[NSProcessInfo processInfo]
                beginActivityWithOptions:opts
                                  reason:@"Gliff background tray remote control"];
        }
        return true;
    }
}

void gliff_enable_background_cursor(void) {
    typedef uint32_t CGSConnectionID;
    typedef CGSConnectionID (*CGSDefaultConnectionFn)(void);
    typedef int (*CGSSetConnectionPropertyFn)(
        CGSConnectionID cid,
        CGSConnectionID target_cid,
        CFStringRef key,
        CFTypeRef value
    );

    static CGSDefaultConnectionFn default_conn = NULL;
    static CGSSetConnectionPropertyFn set_prop = NULL;
    static CGEventSourceRef session_source = NULL;
    static dispatch_once_t once_token;
    dispatch_once(&once_token, ^{
        default_conn = (CGSDefaultConnectionFn)dlsym(RTLD_DEFAULT, "_CGSDefaultConnection");
        if (default_conn == NULL) {
            default_conn = (CGSDefaultConnectionFn)dlsym(RTLD_DEFAULT, "CGSMainConnectionID");
        }
        set_prop = (CGSSetConnectionPropertyFn)dlsym(RTLD_DEFAULT, "CGSSetConnectionProperty");
        session_source = CGEventSourceCreate(kCGEventSourceStateCombinedSessionState);
        if (session_source != NULL) {
            // Match Input Leap / Synergy: eliminate post-warp 250ms/50ms stall
            // and keep local hardware events flowing during warp suppression.
            CGEventSourceSetLocalEventsSuppressionInterval(session_source, 0.0001);
            CGEventSourceSetLocalEventsFilterDuringSuppressionState(
                session_source,
                kCGEventFilterMaskPermitAllEvents,
                kCGEventSuppressionStateSuppressionInterval
            );
        }
    });
    if (default_conn != NULL && set_prop != NULL) {
        CGSConnectionID cid = default_conn();
        set_prop(cid, cid, CFSTR("SetsCursorInBackground"), kCFBooleanTrue);
    }
}

void gliff_cursor_hide(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        gliff_enable_background_cursor();
        CGDisplayHideCursor(CGMainDisplayID());
        // Forces WindowServer to apply cursor visibility immediately even in background
        // (same workaround used by Synergy / Input Leap / Deskflow).
        CGAssociateMouseAndMouseCursorPosition(true);
    });
}

void gliff_cursor_show(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        gliff_enable_background_cursor();
        CGDisplayShowCursor(CGMainDisplayID());
        CGAssociateMouseAndMouseCursorPosition(true);
    });
}

void gliff_tray_set_low_latency_wifi(bool enabled) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_awdl_menu_item != nil) {
            g_awdl_menu_item.state = enabled ? NSControlStateValueOn : NSControlStateValueOff;
        }
    });
}

void gliff_tray_hide(void) {
    @autoreleasepool {
        g_awdl_menu_item = nil;
        if (g_tray_target != nil) {
            [[NSDistributedNotificationCenter defaultCenter] removeObserver:g_tray_target];
            g_tray_target = nil;
        }
        if (g_status_item != nil) {
            [[NSStatusBar systemStatusBar] removeStatusItem:g_status_item];
            g_status_item = nil;
        }
        if (g_tray_activity != nil) {
            [[NSProcessInfo processInfo] endActivity:g_tray_activity];
            g_tray_activity = nil;
        }
        if (NSApp != nil) {
            [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
            if (@available(macOS 14.0, *)) {
                [NSApp activate];
            } else {
                #pragma clang diagnostic push
                #pragma clang diagnostic ignored "-Wdeprecated-declarations"
                [NSApp activateIgnoringOtherApps:YES];
                #pragma clang diagnostic pop
            }
        }
    }
}

typedef void (*GliffLayoutChangedFn)(void *ctx);

static void gliff_translate_uc_level(
    const UCKeyboardLayout *layout,
    uint16_t keycode,
    uint32_t mod_state,
    uint8_t kbd_type,
    uint32_t *out_cp,
    uint8_t *out_dead
) {
    *out_cp = 0;
    *out_dead = 0;
    UInt32 dead_state = 0;
    UniChar chars[8];
    UniCharCount len = 0;
    OSStatus st = UCKeyTranslate(
        layout,
        keycode,
        kUCKeyActionDown,
        mod_state,
        kbd_type,
        0,
        &dead_state,
        8,
        &len,
        chars
    );
    if (st != noErr) {
        return;
    }
    if (dead_state != 0) {
        *out_dead = 1;
        UniChar flush[8];
        UniCharCount flush_len = 0;
        if (UCKeyTranslate(
                layout,
                0x31,
                kUCKeyActionDown,
                0,
                kbd_type,
                kUCKeyTranslateNoDeadKeysMask,
                &dead_state,
                8,
                &flush_len,
                flush) == noErr &&
            flush_len > 0) {
            *out_cp = (uint32_t)flush[0];
        }
        return;
    }
    if (len == 0) {
        return;
    }
    uint32_t cp = (uint32_t)chars[0];
    if (cp >= 0xD800 && cp <= 0xDBFF && len >= 2) {
        uint32_t lo = (uint32_t)chars[1];
        if (lo >= 0xDC00 && lo <= 0xDFFF) {
            cp = 0x10000 + (((cp - 0xD800) << 10) | (lo - 0xDC00));
        }
    }
    *out_cp = cp;
}

bool gliff_macos_snapshot_layout(
    const uint16_t *keycodes,
    size_t count,
    uint32_t *out_cp,
    uint8_t *out_dead
) {
    if (keycodes == NULL || out_cp == NULL || out_dead == NULL || count == 0) {
        return false;
    }
    @autoreleasepool {
        TISInputSourceRef src = TISCopyCurrentKeyboardLayoutInputSource();
        if (src == NULL) {
            src = TISCopyCurrentKeyboardInputSource();
        }
        if (src == NULL) {
            return false;
        }
        CFDataRef data = (CFDataRef)TISGetInputSourceProperty(
            src,
            kTISPropertyUnicodeKeyLayoutData
        );
        if (data == NULL) {
            CFRelease(src);
            return false;
        }
        const UCKeyboardLayout *layout = (const UCKeyboardLayout *)CFDataGetBytePtr(data);
        if (layout == NULL) {
            CFRelease(src);
            return false;
        }
        uint8_t kbd_type = (uint8_t)LMGetKbdType();
        const uint32_t mod_levels[4] = {
            0,
            (uint32_t)(shiftKey >> 8),
            (uint32_t)(optionKey >> 8),
            (uint32_t)((shiftKey | optionKey) >> 8),
        };
        for (size_t i = 0; i < count; i++) {
            for (size_t lvl = 0; lvl < 4; lvl++) {
                gliff_translate_uc_level(
                    layout,
                    keycodes[i],
                    mod_levels[lvl],
                    kbd_type,
                    &out_cp[i * 4 + lvl],
                    &out_dead[i * 4 + lvl]
                );
            }
        }
        CFRelease(src);
        return true;
    }
}

@interface GliffLayoutObserver : NSObject
@property (nonatomic, assign) GliffLayoutChangedFn callback;
@property (nonatomic, assign) void *ctx;
@end

@implementation GliffLayoutObserver
- (void)onLayoutChanged:(NSNotification *)note {
    (void)note;
    if (self.callback != NULL) {
        self.callback(self.ctx);
    }
}
@end

static GliffLayoutObserver *g_layout_observer = nil;

void gliff_macos_watch_layout_changes(GliffLayoutChangedFn cb, void *ctx) {
    @autoreleasepool {
        if (g_layout_observer != nil) {
            [[NSDistributedNotificationCenter defaultCenter] removeObserver:g_layout_observer];
            g_layout_observer = nil;
        }
        if (cb == NULL) {
            return;
        }
        GliffLayoutObserver *obs = [[GliffLayoutObserver alloc] init];
        obs.callback = cb;
        obs.ctx = ctx;
        [[NSDistributedNotificationCenter defaultCenter]
            addObserver:obs
               selector:@selector(onLayoutChanged:)
                   name:(__bridge NSString *)kTISNotifySelectedKeyboardInputSourceChanged
                 object:nil];
        g_layout_observer = obs;
    }
}
