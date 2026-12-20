#import <AppKit/AppKit.h>

// Called on the main thread with the status item owned by Tauri.
bool macrdp_update_tray(NSStatusItem *item, uint32_t fps, uint8_t bars) {
    NSStatusBarButton *button = item.button;
    CGFloat oldWidth = NSWidth(button.frame);
    NSImage *signal = [NSImage imageWithSize:NSMakeSize(15, 12) flipped:NO drawingHandler:^BOOL(NSRect __unused rect) {
        NSColor *color = bars == 4 ? NSColor.systemGreenColor :
                         bars == 2 ? NSColor.systemYellowColor :
                         bars == 1 ? NSColor.systemRedColor : NSColor.labelColor;
        const CGFloat heights[] = {5, 7, 10, 12};
        for (int i = 0; i < 4; i++) {
            [(i < bars ? color : [color colorWithAlphaComponent:0.32]) setFill];
            NSRect bar = NSMakeRect(4 * i, 0, 3, heights[i]);
            [[NSBezierPath bezierPathWithRoundedRect:bar xRadius:1 yRadius:1] fill];
        }
        return YES;
    }];
    if (bars) signal.accessibilityDescription = [NSString stringWithFormat:@"%u/4", bars];
    NSTextAttachment *attachment = [NSTextAttachment new];
    attachment.image = signal;
    attachment.bounds = NSMakeRect(0, -1, 15, 12);
    NSMutableAttributedString *title = [[NSAttributedString attributedStringWithAttachment:attachment] mutableCopy];

    // Figure spaces have the width of a digit without printing leading zeros.
    NSFont *font = [NSFont monospacedDigitSystemFontOfSize:button.font.pointSize weight:NSFontWeightMedium];
    NSString *digits = [[NSString stringWithFormat:@"%3u", fps] stringByReplacingOccurrencesOfString:@" " withString:@"\u2007"];
    NSString *text = [NSString stringWithFormat:@" %@ FPS", digits];
    [title appendAttributedString:[[NSAttributedString alloc] initWithString:text attributes:@{NSFontAttributeName: font}]];
    button.attributedTitle = title;
    return oldWidth != NSWidth(button.frame);
}
