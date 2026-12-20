#include "../driver/route.h"
#include <AudioToolbox/AudioToolbox.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

static AudioObjectPropertyAddress property(AudioObjectPropertySelector selector) {
    return (AudioObjectPropertyAddress){selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
}

static AudioObjectID lookup(AudioObjectPropertySelector selector, CFStringRef uid) {
    AudioObjectPropertyAddress address = property(selector);
    AudioObjectID id = kAudioObjectUnknown;
    UInt32 size = sizeof(id);
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &address,
                               uid ? sizeof(uid) : 0, uid ? &uid : NULL, &size, &id);
    return id;
}

static OSStatus command(AudioObjectID plugin, UInt32 selector, UInt32 size, const void *data) {
    AudioObjectPropertyAddress addr = property(selector);
    CFDataRef packet = CFDataCreateWithBytesNoCopy(NULL, data, size, kCFAllocatorNull);
    if (!packet) return kAudioHardwareUnspecifiedError;
    OSStatus status = AudioObjectSetPropertyData(plugin, &addr, 0, NULL, sizeof(packet), &packet);
    CFRelease(packet);
    return status;
}

static bool setDefault(AudioDeviceID device) {
    AudioObjectPropertyAddress addr = property(kAudioHardwarePropertyDefaultInputDevice);
    OSStatus status = AudioObjectSetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, sizeof(device), &device);
    if (!status) {
        for (int i = 0; i < 50; i++) {
            if (lookup(kAudioHardwarePropertyDefaultInputDevice, NULL) == device) return true;
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, false);
        }
    }
    fprintf(stderr, "Default input change was not applied (OSStatus %d)\n", (int)status);
    return false;
}

static int readPCM(void *data, size_t bytes) {
    ssize_t count;
    do { count = read(STDIN_FILENO, data, bytes); } while (count < 0 && errno == EINTR);
    return (int)count;
}

static bool channelClosed(int timeoutMs) {
    struct pollfd fd = { .fd = STDIN_FILENO, .events = POLLHUP };
    int ready;
    do { ready = poll(&fd, 1, timeoutMs); } while (ready < 0 && errno == EINTR);
    return ready > 0 && (fd.revents & (POLLHUP | POLLERR | POLLNVAL));
}

static uint64_t monotonicNs(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

int macrdp_microphone_run(UInt32 rate, UInt16 channels) {
    int16_t pcm[4096];
    float mono[4096];
    size_t frameBytes = channels * sizeof(int16_t);
    size_t used = 0;
    while (used < frameBytes) {
        int bytes = readPCM((uint8_t *)pcm + used, sizeof(pcm) - used);
        if (bytes <= 0) return bytes == 0 ? 0 : 1;
        used += (size_t)bytes;
    }
    uint64_t firstPCM = monotonicNs();
    AudioObjectID plugin = lookup(kAudioHardwarePropertyTranslateBundleIDToPlugIn, MACRDP_MIC_PLUGIN);
    if (!plugin) { fprintf(stderr, "macrdp Microphone HAL plug-in is not loaded\n"); return 1; }
    if (channelClosed(0)) return 0;

    AudioDeviceID previous = lookup(kAudioHardwarePropertyDefaultInputDevice, NULL);
    AudioObjectPropertyAddress uidAddr = property(kAudioDevicePropertyDeviceUID);
    CFStringRef previousUID = NULL;
    UInt32 size = sizeof(previousUID);
    if (previous) AudioObjectGetPropertyData(previous, &uidAddr, 0, NULL, &size, &previousUID);

    int result = 1;
    AudioDeviceID device = kAudioObjectUnknown;
    OSStatus status = command(plugin, MicConnect, sizeof(rate), &rate);
    if (status) {
        fprintf(stderr, "Could not publish remote input (OSStatus %d)\n", (int)status);
        if (previousUID) CFRelease(previousUID);
        return 1;
    }
    for (int i = 0; i < 100 && !device; i++) {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, false);
        device = lookup(kAudioHardwarePropertyTranslateUIDToDevice, MACRDP_MIC_UID);
    }
    if (!device) { fprintf(stderr, "Remote microphone did not appear\n"); goto finish; }
    if (channelClosed(0)) { result = 0; goto finish; }
    AudioDeviceID current = lookup(kAudioHardwarePropertyDefaultInputDevice, NULL);
    if (current == previous || !current) {
        if (!setDefault(device)) goto finish;
    }
    fprintf(stderr, "Remote input ready (%u Hz, %u channels, device setup %llu ms)\n",
            rate, channels, (monotonicNs() - firstPCM) / 1000000ULL);
    struct pollfd input = { .fd = STDIN_FILENO, .events = POLLIN };
    uint64_t queuedUntil = 0;
    uint64_t backlogSince = 0;
    uint64_t reportStart = monotonicNs();
    size_t peakBuffered = 0, overBudget = 0, blocks = 0;
    bool closing = false;
    for (;;) {
        size_t frames = used / frameBytes;
        for (size_t i = 0; i < frames; i++) {
            int sum = pcm[i * channels];
            if (channels == 2) sum += pcm[i * channels + 1];
            mono[i] = sum / (32768.0f * channels);
        }
        if (frames) {
            // After slow device publication, feed buffered speech at its sample
            // rate so a burst cannot overwrite audio the HAL has yet to read.
            uint64_t now = monotonicNs();
            const uint64_t lead = 40000000; // 40 ms, independent of the negotiated packet size
            if (!closing && queuedUntil > now + lead) {
                int waitMs = (int)((queuedUntil - now - lead + 999999) / 1000000);
                closing = channelClosed(waitMs);
                now = monotonicNs();
            }
            // At equal input and output rates, a delayed burst would otherwise
            // stay queued indefinitely. Ignore short bursts and allow 40 ms
            // of socket jitter beyond the block we are about to deliver.
            size_t outputFrames = frames;
            int pending = 0;
            const size_t reserve = rate / 25;
            // Count the current block as well as the unread socket data. Neither
            // includes audio already handed to the virtual device.
            size_t unread = ioctl(STDIN_FILENO, FIONREAD, &pending) == 0 && pending > 0
                ? (size_t)pending / frameBytes : 0;
            if (frames + unread > peakBuffered) peakBuffered = frames + unread;
            blocks++;
            if (frames + unread > rate / 5) overBudget++;
            if (now - reportStart >= 5000000000ULL) {
                fprintf(stderr, "Peak PCM before HAL %zu ms, %zu of %zu blocks over 200 ms\n",
                        peakBuffered * 1000 / rate, overBudget, blocks);
                peakBuffered = overBudget = blocks = 0;
                reportStart = now;
            }
            if (!closing && queuedUntil > now && unread > reserve) {
                if (!backlogSince) backlogSince = now;
                if (now - backlogSince >= 250000000ULL) {
                    // Aim to recover the excess over five seconds, capped at
                    // 51 input frames per 50 output frames (2% faster).
                    size_t excess = unread - reserve;
                    size_t reduction = frames * excess / (5 * rate);
                    outputFrames -= reduction < frames / 51 ? reduction : frames / 51;
                }
            } else {
                backlogSince = 0;
            }
            if (outputFrames < frames) {
                // Interpolate forward in place. The source stays ahead of
                // the write position, so the entire input block is consumed.
                for (size_t i = 0; i < outputFrames; i++) {
                    size_t pos = i * frames;
                    size_t left = pos / outputFrames;
                    float fraction = (float)(pos % outputFrames) / outputFrames;
                    mono[i] = mono[left] + (mono[left + 1] - mono[left]) * fraction;
                }
            }
            queuedUntil = (queuedUntil > now ? queuedUntil : now) + outputFrames * 1000000000ULL / rate;
            status = command(plugin, MicSamples, (UInt32)(outputFrames * sizeof(float)), mono);
            used -= frames * frameBytes;
            if (used) memmove(pcm, (uint8_t *)pcm + frames * frameBytes, used);
        }
        if (status) { fprintf(stderr, "Sending PCM failed (OSStatus %d)\n", (int)status); break; }
        int ready;
        do { ready = poll(&input, 1, 1000); } while (ready < 0 && errno == EINTR);
        if (ready == 0) {
            status = command(plugin, MicHeartbeat, sizeof(rate), &rate);
        } else if (ready > 0 && (input.revents & (POLLIN | POLLHUP))) {
            // The sender can close with PCM still queued. Drain to EOF so the
            // last frames reach the device, without delaying default restoration.
            closing = (input.revents & POLLHUP) != 0;
            int bytes = readPCM((uint8_t *)pcm + used, sizeof(pcm) - used);
            if (bytes <= 0) { result = bytes == 0 ? 0 : 1; break; }
            used += (size_t)bytes;
        } else {
            break;
        }
    }

finish:
    if (device && previousUID && lookup(kAudioHardwarePropertyDefaultInputDevice, NULL) == device) {
        AudioDeviceID prior = lookup(kAudioHardwarePropertyTranslateUIDToDevice, previousUID);
        if (prior) setDefault(prior);
    }
    if (previousUID) CFRelease(previousUID);
    if (command(plugin, MicDisconnect, sizeof(rate), &rate) != noErr) result = 1;
    return result;
}
