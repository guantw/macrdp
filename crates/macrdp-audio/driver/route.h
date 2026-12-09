#pragma once
#include <CoreAudio/CoreAudio.h>

#define MACRDP_MIC_PLUGIN CFSTR("com.macrdp.microphone.driver")
#define MACRDP_MIC_UID CFSTR("com.macrdp.remote-microphone")

// Custom HAL properties on the plug-in object. PCM is float32 mono at the
// rate selected when the RDP input opens. No physical input or output is used.
enum { MicConnect = 'mrOn', MicSamples = 'mrIn', MicHeartbeat = 'mrHb', MicDisconnect = 'mrOf' };
