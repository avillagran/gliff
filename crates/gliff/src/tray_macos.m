#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include <stdbool.h>

typedef void (*GliffTrayClickFn)(void *ctx);

@interface GliffTrayTarget : NSObject
@property (nonatomic, assign) GliffTrayClickFn callback;
@property (nonatomic, assign) void *ctx;
@end

@implementation GliffTrayTarget
- (void)onStatusItemClick:(id)sender {
    (void)sender;
    if (self.callback != NULL) {
        self.callback(self.ctx);
    }
}
@end

static NSStatusItem *g_status_item = nil;
static GliffTrayTarget *g_tray_target = nil;

static NSImage *gliff_make_tray_icon(void) {
    NSImage *img = [NSImage imageWithSize:NSMakeSize(18.0, 18.0)
                                  flipped:NO
                           drawingHandler:^BOOL(NSRect dstRect) {
        (void)dstRect;
        [[NSColor blackColor] setStroke];
        [[NSColor blackColor] setFill];

        // Monochrome display + active control dot template icon (adapts to Light/Dark menu bar).
        NSBezierPath *frame = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(2.0, 5.5, 14.0, 10.0)
                                                              xRadius:2.0
                                                              yRadius:2.0];
        [frame setLineWidth:1.5];
        [frame stroke];

        NSBezierPath *dot = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(7.5, 9.0, 3.0, 3.0)];
        [dot fill];

        NSBezierPath *stand = [NSBezierPath bezierPath];
        [stand setLineWidth:1.5];
        [stand setLineCapStyle:NSLineCapStyleRound];
        [stand moveToPoint:NSMakePoint(9.0, 5.5)];
        [stand lineToPoint:NSMakePoint(9.0, 3.0)];
        [stand moveToPoint:NSMakePoint(6.0, 3.0)];
        [stand lineToPoint:NSMakePoint(12.0, 3.0)];
        [stand stroke];

        return YES;
    }];
    [img setTemplate:YES];
    return img;
}

bool gliff_tray_show(const char *tooltip_utf8, GliffTrayClickFn on_click, void *ctx) {
    @autoreleasepool {
        if (g_status_item != nil) {
            [[NSStatusBar systemStatusBar] removeStatusItem:g_status_item];
            g_status_item = nil;
            g_tray_target = nil;
        }

        NSStatusItem *item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
        if (item == nil) {
            return false;
        }

        GliffTrayTarget *target = [[GliffTrayTarget alloc] init];
        target.callback = on_click;
        target.ctx = ctx;

        NSStatusBarButton *button = item.button;
        if (button != nil) {
            button.image = gliff_make_tray_icon();
            button.imagePosition = NSImageOnly;
            if (tooltip_utf8 != NULL) {
                NSString *tip = [NSString stringWithUTF8String:tooltip_utf8];
                if (tip != nil) {
                    button.toolTip = tip;
                }
            }
            button.target = target;
            button.action = @selector(onStatusItemClick:);
            [button sendActionOn:(NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp)];
        }

        g_status_item = item;
        g_tray_target = target;

        if (NSApp != nil) {
            [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        }
        return true;
    }
}

void gliff_tray_hide(void) {
    @autoreleasepool {
        if (g_status_item != nil) {
            [[NSStatusBar systemStatusBar] removeStatusItem:g_status_item];
            g_status_item = nil;
        }
        g_tray_target = nil;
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
