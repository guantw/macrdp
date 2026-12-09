#include "route.h"
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CFPlugInCOM.h>
#include <dispatch/dispatch.h>
#include <mach/mach_time.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <string.h>

enum { Plugin = kAudioObjectPlugInObject, Device = 2, Stream = 3, Period = 512, RingSize = 32768 };
static AudioServerPlugInHostRef host;
static AudioServerPlugInDriverInterface interface;
static AudioServerPlugInDriverInterface *driver = &interface;
static atomic_uint references = 1;
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static _Atomic pid_t owner;
static atomic_uint rate = 48000, ioClients;
static atomic_bool streamActive = true;
static atomic_ullong anchor;
static double ticksPerSecond;
static UInt64 lastPacket, epoch, validStart, writeEnd;
static float samples[RingSize];
static const AudioServerPlugInCustomPropertyInfo commands[] = {
    {MicConnect, kAudioServerPlugInCustomPropertyDataTypeCFPropertyList, kAudioServerPlugInCustomPropertyDataTypeNone},
    {MicSamples, kAudioServerPlugInCustomPropertyDataTypeCFPropertyList, kAudioServerPlugInCustomPropertyDataTypeNone},
    {MicHeartbeat, kAudioServerPlugInCustomPropertyDataTypeCFPropertyList, kAudioServerPlugInCustomPropertyDataTypeNone},
    {MicDisconnect, kAudioServerPlugInCustomPropertyDataTypeCFPropertyList, kAudioServerPlugInCustomPropertyDataTypeNone},
};

static UInt64 sampleTime(UInt64 now) {
    return (UInt64)((now - atomic_load(&anchor)) * (double)atomic_load(&rate) / ticksPerSecond);
}

static void publishChanges(void) {
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        AudioObjectPropertyAddress changes[] = {
            {kAudioPlugInPropertyDeviceList, kAudioObjectPropertyScopeGlobal, 0},
            {kAudioObjectPropertyOwnedObjects, kAudioObjectPropertyScopeGlobal, 0},
        };
        host->PropertiesChanged(host, Plugin, 2, changes);
    });
}

// The helper normally removes the device explicitly. A dead producer must also
// disappear, including when its owning application is force quit.
static void expireProducer(UInt64 session) {
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC),
                   dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        os_unfair_lock_lock(&lock);
        bool same = owner && epoch == session;
        bool expired = same && mach_absolute_time() - lastPacket > ticksPerSecond * 5;
        if (expired) owner = 0;
        os_unfair_lock_unlock(&lock);
        if (expired) publishChanges();
        else if (same) expireProducer(session);
    });
}

static HRESULT query(void *self, REFIID iid, LPVOID *out) {
    if (!out) return E_POINTER;
    CFUUIDRef requested = CFUUIDCreateFromUUIDBytes(NULL, iid);
    bool supported = CFEqual(requested, IUnknownUUID) || CFEqual(requested, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(requested);
    *out = supported ? &driver : NULL;
    if (supported) atomic_fetch_add(&references, 1);
    return supported ? S_OK : E_NOINTERFACE;
}
static ULONG retain(void *self) { return atomic_fetch_add(&references, 1) + 1; }
static ULONG release(void *self) { return atomic_fetch_sub(&references, 1) - 1; }
static OSStatus initialize(AudioServerPlugInDriverRef self, AudioServerPlugInHostRef h) {
    host = h;
    mach_timebase_info_data_t timebase;
    mach_timebase_info(&timebase);
    ticksPerSecond = 1.0e9 * timebase.denom / timebase.numer;
    anchor = mach_absolute_time();
    return noErr;
}

static OSStatus createDevice(AudioServerPlugInDriverRef d, CFDictionaryRef spec, const AudioServerPlugInClientInfo *client, AudioObjectID *out) { return kAudioHardwareUnsupportedOperationError; }
static OSStatus destroyDevice(AudioServerPlugInDriverRef d, AudioObjectID id) { return kAudioHardwareUnsupportedOperationError; }
static OSStatus deviceClient(AudioServerPlugInDriverRef d, AudioObjectID id, const AudioServerPlugInClientInfo *c) { return id == Device ? noErr : kAudioHardwareBadObjectError; }
static OSStatus configure(AudioServerPlugInDriverRef d, AudioObjectID id, UInt64 action, void *info) { return kAudioHardwareUnsupportedOperationError; }

// Size queries and reads share the same property definitions.
typedef struct { UInt32 capacity, *size; void *data; } Reply;
static OSStatus value(Reply reply, const void *p, UInt32 n) {
    *reply.size = n;
    if (!reply.data || n == 0) return noErr;
    if (reply.capacity < n) return kAudioHardwareBadPropertySizeError;
    memcpy(reply.data, p, n);
    return noErr;
}
static OSStatus number(Reply reply, UInt32 n) { return value(reply, &n, sizeof(n)); }
static OSStatus string(Reply reply, CFStringRef s) {
    OSStatus status = value(reply, &s, sizeof(s));
    if (status == noErr && reply.data) CFRetain(s);
    return status;
}
static OSStatus property(AudioObjectID obj, const AudioObjectPropertyAddress *addr,
                         UInt32 qualifierSize, const void *qualifier, Reply reply) {
    if (obj != Plugin && obj != Device && obj != Stream) return kAudioHardwareBadObjectError;
    bool input = addr->mScope != kAudioDevicePropertyScopeOutput;
    UInt32 selector = addr->mSelector;
    switch (selector) {
        case kAudioObjectPropertyBaseClass: return number(reply, kAudioObjectClassID);
        case kAudioObjectPropertyClass:
            return number(reply, obj == Plugin ? kAudioPlugInClassID : obj == Device ? kAudioDeviceClassID : kAudioStreamClassID);
        case kAudioObjectPropertyOwner:
            return number(reply, obj == Plugin ? kAudioObjectUnknown : obj == Device ? Plugin : Device);
        case kAudioObjectPropertyName:
            return string(reply, CFSTR("macrdp Microphone"));
        case kAudioObjectPropertyManufacturer:
            return string(reply, CFSTR("macrdp"));
        case kAudioObjectPropertyOwnedObjects:
            if (obj == Plugin && owner) return number(reply, Device);
            if (obj == Device && input) return number(reply, Stream);
            return value(reply, NULL, 0);
    }
    if (obj == Plugin) {
        switch (selector) {
            case kAudioPlugInPropertyBundleID: return string(reply, MACRDP_MIC_PLUGIN);
            case kAudioPlugInPropertyDeviceList:
                return owner ? number(reply, Device) : value(reply, NULL, 0);
            case kAudioPlugInPropertyTranslateUIDToDevice: {
                bool matches = qualifierSize == sizeof(CFStringRef) && qualifier
                    && *(CFStringRef const *)qualifier && CFEqual(*(CFStringRef const *)qualifier, MACRDP_MIC_UID);
                return number(reply, owner && matches ? Device : kAudioObjectUnknown);
            }
            case kAudioPlugInPropertyResourceBundle: return string(reply, CFSTR(""));
            case kAudioObjectPropertyCustomPropertyInfoList: return value(reply, commands, sizeof(commands));
            case MicConnect: case MicSamples: case MicHeartbeat: case MicDisconnect: {
                CFDataRef empty = NULL;
                if (reply.data && reply.capacity >= sizeof(empty)) empty = CFDataCreate(NULL, NULL, 0);
                return value(reply, &empty, sizeof(empty));
            }
        }
    }
    if (obj == Device) {
        switch (selector) {
            case kAudioDevicePropertyDeviceUID: case kAudioDevicePropertyModelUID:
                return string(reply, MACRDP_MIC_UID);
            case kAudioDevicePropertyTransportType: return number(reply, kAudioDeviceTransportTypeVirtual);
            case kAudioDevicePropertyDeviceIsAlive: return number(reply, owner != 0);
            case kAudioDevicePropertyDeviceIsRunning: return number(reply, ioClients != 0);
            case kAudioDevicePropertyDeviceCanBeDefaultDevice: return number(reply, input);
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyIsHidden: case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset: case kAudioDevicePropertyClockDomain: return number(reply, 0);
            case kAudioObjectPropertyControlList: return value(reply, NULL, 0);
            case kAudioDevicePropertyStreams: return input ? number(reply, Stream) : value(reply, NULL, 0);
            case kAudioDevicePropertyNominalSampleRate: {
                Float64 hz = atomic_load(&rate); return value(reply, &hz, sizeof(hz));
            }
            case kAudioDevicePropertyAvailableNominalSampleRates: {
                Float64 hz = atomic_load(&rate); AudioValueRange r = {hz, hz}; return value(reply, &r, sizeof(r));
            }
            case kAudioDevicePropertyZeroTimeStampPeriod: return number(reply, Period);
        }
    }
    if (obj == Stream) {
        switch (selector) {
            case kAudioStreamPropertyIsActive: return number(reply, streamActive);
            case kAudioStreamPropertyDirection: case kAudioStreamPropertyStartingChannel: return number(reply, 1);
            case kAudioStreamPropertyTerminalType: return number(reply, kAudioStreamTerminalTypeMicrophone);
            case kAudioStreamPropertyLatency: return number(reply, 0);
            case kAudioStreamPropertyVirtualFormat: case kAudioStreamPropertyPhysicalFormat:
            case kAudioStreamPropertyAvailableVirtualFormats: case kAudioStreamPropertyAvailablePhysicalFormats: {
                Float64 hz = atomic_load(&rate);
                AudioStreamRangedDescription f = {
                    .mFormat = {hz, kAudioFormatLinearPCM, kAudioFormatFlagsNativeFloatPacked, 4, 1, 4, 1, 32, 0},
                    .mSampleRateRange = {hz, hz},
                };
                return (selector == kAudioStreamPropertyVirtualFormat || selector == kAudioStreamPropertyPhysicalFormat)
                    ? value(reply, &f.mFormat, sizeof(f.mFormat)) : value(reply, &f, sizeof(f));
            }
        }
    }
    return kAudioHardwareUnknownPropertyError;
}

static Boolean has(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *addr) {
    UInt32 size;
    return addr && property(id, addr, 0, NULL, (Reply){0, &size, NULL}) == noErr;
}
static OSStatus settable(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid,
                         const AudioObjectPropertyAddress *addr, Boolean *out) {
    if (!has(d, id, pid, addr)) return kAudioHardwareUnknownPropertyError;
    *out = (id == Plugin && (addr->mSelector == MicConnect || addr->mSelector == MicSamples ||
                             addr->mSelector == MicHeartbeat || addr->mSelector == MicDisconnect)) ||
           (id == Stream && addr->mSelector == kAudioStreamPropertyIsActive);
    return noErr;
}
static OSStatus sizeOf(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid,
                       const AudioObjectPropertyAddress *a, UInt32 qn, const void *q, UInt32 *size) {
    return property(id, a, qn, q, (Reply){0, size, NULL});
}
static OSStatus get(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a,
                    UInt32 qn, const void *q, UInt32 n, UInt32 *written, void *p) {
    return property(id, a, qn, q, (Reply){n, written, p});
}

static OSStatus set(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a,
                    UInt32 qn, const void *q, UInt32 n, const void *p) {
    if (id == Stream && a->mSelector == kAudioStreamPropertyIsActive && n == sizeof(UInt32)) {
        streamActive = *(const UInt32 *)p != 0;
        return noErr;
    }
    if (id != Plugin || pid <= 0) return kAudioHardwareIllegalOperationError;
    if (!p || n != sizeof(CFPropertyListRef)) return kAudioHardwareBadPropertySizeError;
    CFDataRef packet = *(CFDataRef const *)p;
    if (!packet || CFGetTypeID(packet) != CFDataGetTypeID()) return kAudioHardwareIllegalOperationError;
    CFIndex length = CFDataGetLength(packet);
    if (length > RingSize * sizeof(float)) return kAudioHardwareBadPropertySizeError;
    n = (UInt32)length;
    p = CFDataGetBytePtr(packet);
    OSStatus status = noErr;
    bool changed = false;
    UInt64 newSession = 0;
    os_unfair_lock_lock(&lock);
    if (a->mSelector == MicConnect && !owner && n == sizeof(UInt32)) {
        UInt32 hz;
        memcpy(&hz, p, sizeof(hz));
        if (hz == 48000 || hz == 44100 || hz == 16000) {
            rate = hz;
            lastPacket = mach_absolute_time();
            anchor = lastPacket;
            validStart = writeEnd = 0;
            streamActive = true;
            owner = pid;
            newSession = ++epoch;
            changed = true;
        } else status = kAudioDeviceUnsupportedFormatError;
    } else if (owner != pid) {
        status = kAudioHardwareIllegalOperationError;
    } else if (a->mSelector == MicSamples && n && n % sizeof(float) == 0 && n <= RingSize * sizeof(float)) {
        lastPacket = mach_absolute_time();
        UInt32 count = n / sizeof(float);
        UInt64 now = sampleTime(lastPacket);
        if (writeEnd < now || writeEnd + count > now + RingSize) {
            validStart = writeEnd = now + atomic_load(&rate) / 25;
        }
        UInt32 offset = writeEnd % RingSize;
        UInt32 first = count < RingSize - offset ? count : RingSize - offset;
        memcpy(samples + offset, p, first * sizeof(float));
        memcpy(samples, (const float *)p + first, (count - first) * sizeof(float));
        writeEnd += count;
        if (writeEnd > RingSize && validStart < writeEnd - RingSize) validStart = writeEnd - RingSize;
    } else if (a->mSelector == MicHeartbeat) {
        lastPacket = mach_absolute_time();
    } else if (a->mSelector == MicDisconnect) {
        owner = 0;
        changed = true;
    } else status = kAudioHardwareIllegalOperationError;
    os_unfair_lock_unlock(&lock);
    if (changed) publishChanges();
    if (newSession) expireProducer(newSession);
    return status;
}

static OSStatus startIO(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client) {
    if (id != Device) return kAudioHardwareBadObjectError;
    atomic_fetch_add(&ioClients, 1);
    return noErr;
}
static OSStatus stopIO(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client) {
    if (id != Device) return kAudioHardwareBadObjectError;
    atomic_fetch_sub(&ioClients, 1);
    return noErr;
}
static OSStatus timestamp(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client,
                          Float64 *sample, UInt64 *hostTime, UInt64 *seed) {
    UInt64 frame = sampleTime(mach_absolute_time()) / Period * Period;
    *sample = frame;
    *hostTime = atomic_load(&anchor) + (UInt64)(frame * ticksPerSecond / atomic_load(&rate));
    *seed = 1;
    return noErr;
}
static OSStatus willDo(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client, UInt32 op,
                       Boolean *will, Boolean *inPlace) {
    *will = op == kAudioServerPlugInIOOperationReadInput;
    *inPlace = true;
    return noErr;
}
static OSStatus ioBoundary(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client, UInt32 op,
                           UInt32 frames, const AudioServerPlugInIOCycleInfo *cycle) { return noErr; }
static OSStatus doIO(AudioServerPlugInDriverRef d, AudioObjectID id, AudioObjectID stream, UInt32 client,
                     UInt32 op, UInt32 frames, const AudioServerPlugInIOCycleInfo *cycle, void *out, void *secondary) {
    if (op != kAudioServerPlugInIOOperationReadInput || !out) return kAudioHardwareUnsupportedOperationError;
    memset(out, 0, (size_t)frames * sizeof(float));
    if (cycle->mInputTime.mSampleTime < 0 || !streamActive || !os_unfair_lock_trylock(&lock)) return noErr;
    UInt64 begin = (UInt64)cycle->mInputTime.mSampleTime;
    UInt64 first = begin > validStart ? begin : validStart;
    UInt64 end = begin + frames < writeEnd ? begin + frames : writeEnd;
    if (owner && end > first) {
        UInt32 offset = first % RingSize, count = (UInt32)(end - first);
        UInt32 n = count < RingSize - offset ? count : RingSize - offset;
        float *dst = (float *)out + (first - begin);
        memcpy(dst, samples + offset, n * sizeof(float));
        memcpy(dst + n, samples, (count - n) * sizeof(float));
    }
    os_unfair_lock_unlock(&lock);
    return noErr;
}

static AudioServerPlugInDriverInterface interface = {
    .QueryInterface = query, .AddRef = retain, .Release = release, .Initialize = initialize,
    .CreateDevice = createDevice, .DestroyDevice = destroyDevice,
    .AddDeviceClient = deviceClient, .RemoveDeviceClient = deviceClient,
    .PerformDeviceConfigurationChange = configure, .AbortDeviceConfigurationChange = configure,
    .HasProperty = has, .IsPropertySettable = settable, .GetPropertyDataSize = sizeOf,
    .GetPropertyData = get, .SetPropertyData = set,
    .StartIO = startIO, .StopIO = stopIO, .GetZeroTimeStamp = timestamp, .WillDoIOOperation = willDo,
    .BeginIOOperation = ioBoundary, .DoIOOperation = doIO, .EndIOOperation = ioBoundary,
};

__attribute__((visibility("default")))
void *MacrdpMicrophoneFactory(CFAllocatorRef allocator, CFUUIDRef type) {
    return CFEqual(type, kAudioServerPlugInTypeUUID) ? &driver : NULL;
}
