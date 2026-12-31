#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>

bool macrdp_prefers_chinese(void) {
    return [NSBundle.mainBundle.preferredLocalizations.firstObject hasPrefix:@"zh"];
}

// Use a native file drag so Settings receives the running bundle's URL.
@interface MacrdpPermissionView : NSView <NSDraggingSource, NSWindowDelegate>
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic, strong) NSTextField *hint;
@end

@implementation MacrdpPermissionView

- (instancetype)initWithFrame:(NSRect)frame {
    if ((self = [super initWithFrame:frame])) {
        NSImageView *icon = [NSImageView imageViewWithImage:NSApp.applicationIconImage];
        icon.frame = NSMakeRect(12, 10, 48, 48);
        [self addSubview:icon];

        NSTextField *name = [NSTextField labelWithString:NSBundle.mainBundle.bundleURL.lastPathComponent];
        name.font = [NSFont systemFontOfSize:14 weight:NSFontWeightSemibold];
        name.frame = NSMakeRect(68, 35, 160, 20);
        [self addSubview:name];
        NSTextField *hint = [NSTextField labelWithString:@""];
        self.hint = hint;
        hint.font = [NSFont systemFontOfSize:12];
        hint.textColor = NSColor.secondaryLabelColor;
        hint.frame = NSMakeRect(68, 14, frame.size.width - 80, 18);
        [self addSubview:hint];
    }
    return self;
}

- (NSView *)hitTest:(NSPoint)point {
    return [super hitTest:point] ? self : nil;
}

- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    return YES;
}

- (void)resetCursorRects {
    [self addCursorRect:self.bounds cursor:NSCursor.openHandCursor];
}

- (void)mouseDragged:(NSEvent *)event {
    NSPoint point = [self convertPoint:event.locationInWindow fromView:nil];
    NSDraggingItem *item = [[NSDraggingItem alloc] initWithPasteboardWriter:NSBundle.mainBundle.bundleURL];
    [item setDraggingFrame:NSMakeRect(point.x - 24, point.y - 24, 48, 48)
                  contents:NSApp.applicationIconImage];
    [self beginDraggingSessionWithItems:@[item] event:event source:self];
}

- (NSDragOperation)draggingSession:(NSDraggingSession *)session
        sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    return NSDragOperationCopy | NSDragOperationLink | NSDragOperationGeneric;
}

- (void)applicationChanged:(NSNotification *)notification {
    NSRunningApplication *active = notification.userInfo[NSWorkspaceApplicationKey];
    if (![active.bundleIdentifier isEqualToString:@"com.apple.systempreferences"]) {
        [self.window close];
    }
}

- (void)windowWillClose:(NSNotification *)notification {
    [self.timer invalidate];
    self.timer = nil;
    [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:self];
}

@end

void macrdp_show_permission_panel(bool screenCapture, bool chinese) {
    static NSPanel *panel;
    [panel close];
    if (![NSBundle.mainBundle.bundleURL.pathExtension isEqualToString:@"app"]) return;
    if (screenCapture ? CGPreflightScreenCaptureAccess() : AXIsProcessTrusted()) return;

    if (!panel) {
        NSRect frame = NSMakeRect(0, 0, 288, 68);
        panel = [[NSPanel alloc] initWithContentRect:frame
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskNonactivatingPanel
            backing:NSBackingStoreBuffered defer:NO];
        panel.releasedWhenClosed = NO;
        panel.floatingPanel = YES;
        panel.hidesOnDeactivate = NO;
        panel.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace |
                                   NSWindowCollectionBehaviorFullScreenAuxiliary;
        panel.contentView = [[MacrdpPermissionView alloc] initWithFrame:frame];
    }
    MacrdpPermissionView *view = (MacrdpPermissionView *)panel.contentView;
    panel.delegate = view;
    view.hint.stringValue = chinese ? @"拖入权限列表，再打开开关" : @"Drag into the list, then turn it on";
    panel.title = screenCapture ? (chinese ? @"屏幕录制" : @"Screen Recording")
                                : (chinese ? @"辅助功能" : @"Accessibility");
    NSScreen *screen = NSScreen.mainScreen;
    for (NSScreen *candidate in NSScreen.screens) {
        if (NSMouseInRect(NSEvent.mouseLocation, candidate.frame, NO)) {
            screen = candidate;
            break;
        }
    }
    NSRect area = screen.visibleFrame;
    [panel setFrameOrigin:NSMakePoint(NSMinX(area) + 16, NSMidY(area) - NSHeight(panel.frame) / 2)];
    [panel orderFrontRegardless];
    [NSWorkspace.sharedWorkspace.notificationCenter addObserver:view selector:@selector(applicationChanged:)
        name:NSWorkspaceDidActivateApplicationNotification object:nil];
    // Only preflight while the helper is visible. Dropping an app in
    // Settings does not tell us whether the user actually enabled it.
    view.timer = [NSTimer scheduledTimerWithTimeInterval:1 repeats:YES block:^(NSTimer * __unused timer) {
        if (screenCapture ? CGPreflightScreenCaptureAccess() : AXIsProcessTrusted()) [panel close];
    }];
}
