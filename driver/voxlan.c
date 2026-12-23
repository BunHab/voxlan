// The "voxlan" microphone on a Mac. voxlan plays the phone into the output side, and other apps
// record it from the input side. macOS only lets this in as a plug-in for its audio server, which
// asks for everything through the one big property table below.

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>

enum { PLUGIN = kAudioObjectPlugInObject, DEVICE, MIC, PLAY };
enum { CHANNELS = 2, RING = 16384 };
#define RATE 48000.0
#define UID CFSTR("app.voxlan.microphone")

static AudioServerPlugInDriverInterface vtable;
static AudioServerPlugInDriverInterface *driver = &vtable;
static _Atomic ULONG refs = 1;

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static UInt32 running;
static _Atomic UInt64 anchor;
static Float64 ticks_per_frame;

static Float32 ring[RING * CHANNELS];
// The stretch of time the ring holds sound for. Everything outside it reads as silence.
static _Atomic SInt64 from, until;

// ---- Properties ----

typedef struct {
    void *data;
    UInt32 room, size;
    Boolean cut;
} Out;

static OSStatus put(Out *o, const void *what, UInt32 n) {
    if (o->data) {
        if (o->size + n > o->room) {
            o->cut = true;
            return 0;
        }
        memcpy((char *)o->data + o->size, what, n);
    }
    o->size += n;
    return 0;
}

#define PUT(type, value) return put(o, &(type){value}, sizeof(type))

static AudioStreamBasicDescription format(void) {
    return (AudioStreamBasicDescription){
        .mSampleRate = RATE,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked,
        .mBytesPerPacket = CHANNELS * sizeof(Float32),
        .mFramesPerPacket = 1,
        .mBytesPerFrame = CHANNELS * sizeof(Float32),
        .mChannelsPerFrame = CHANNELS,
        .mBitsPerChannel = 32,
    };
}

static OSStatus streams(Out *o, AudioObjectPropertyScope scope) {
    if (scope != kAudioObjectPropertyScopeOutput) put(o, &(AudioObjectID){MIC}, sizeof(AudioObjectID));
    if (scope != kAudioObjectPropertyScopeInput) put(o, &(AudioObjectID){PLAY}, sizeof(AudioObjectID));
    return 0;
}

static OSStatus plugin(const AudioObjectPropertyAddress *a, const void *qualifier, Out *o) {
    switch (a->mSelector) {
    case kAudioObjectPropertyBaseClass: PUT(AudioClassID, kAudioObjectClassID);
    case kAudioObjectPropertyClass: PUT(AudioClassID, kAudioPlugInClassID);
    case kAudioObjectPropertyOwner: PUT(AudioObjectID, kAudioObjectUnknown);
    case kAudioObjectPropertyManufacturer: PUT(CFStringRef, CFSTR("voxlan"));
    case kAudioObjectPropertyOwnedObjects:
    case kAudioPlugInPropertyDeviceList: PUT(AudioObjectID, DEVICE);
    case kAudioPlugInPropertyTranslateUIDToDevice: {
        CFStringRef uid = qualifier ? *(const CFStringRef *)qualifier : NULL;
        PUT(AudioObjectID, uid && CFEqual(uid, UID) ? DEVICE : kAudioObjectUnknown);
    }
    case kAudioPlugInPropertyResourceBundle: PUT(CFStringRef, CFSTR(""));
    }
    return kAudioHardwareUnknownPropertyError;
}

static OSStatus device(const AudioObjectPropertyAddress *a, Out *o) {
    switch (a->mSelector) {
    case kAudioObjectPropertyBaseClass: PUT(AudioClassID, kAudioObjectClassID);
    case kAudioObjectPropertyClass: PUT(AudioClassID, kAudioDeviceClassID);
    case kAudioObjectPropertyOwner: PUT(AudioObjectID, PLUGIN);
    case kAudioObjectPropertyName: PUT(CFStringRef, CFSTR("voxlan"));
    case kAudioObjectPropertyManufacturer: PUT(CFStringRef, CFSTR("voxlan"));
    case kAudioDevicePropertyDeviceUID: PUT(CFStringRef, UID);
    case kAudioDevicePropertyModelUID: PUT(CFStringRef, CFSTR("app.voxlan.microphone.model"));
    case kAudioDevicePropertyTransportType: PUT(UInt32, kAudioDeviceTransportTypeVirtual);
    case kAudioDevicePropertyRelatedDevices: PUT(AudioObjectID, DEVICE);
    case kAudioDevicePropertyClockDomain: PUT(UInt32, 0);
    case kAudioDevicePropertyDeviceIsAlive: PUT(UInt32, 1);
    case kAudioDevicePropertyDeviceIsRunning: {
        pthread_mutex_lock(&lock);
        UInt32 on = running > 0;
        pthread_mutex_unlock(&lock);
        PUT(UInt32, on);
    }
    // Fine as anyone's microphone, but it must never end up as the Mac's speakers.
    case kAudioDevicePropertyDeviceCanBeDefaultDevice: PUT(UInt32, a->mScope == kAudioObjectPropertyScopeInput);
    case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice: PUT(UInt32, 0);
    case kAudioDevicePropertyLatency: PUT(UInt32, 0);
    case kAudioDevicePropertySafetyOffset: PUT(UInt32, 0);
    case kAudioObjectPropertyOwnedObjects:
    case kAudioDevicePropertyStreams: return streams(o, a->mScope);
    case kAudioObjectPropertyControlList: return 0;
    case kAudioDevicePropertyNominalSampleRate: PUT(Float64, RATE);
    case kAudioDevicePropertyAvailableNominalSampleRates: {
        AudioValueRange only = {RATE, RATE};
        return put(o, &only, sizeof only);
    }
    case kAudioDevicePropertyIsHidden: PUT(UInt32, 0);
    case kAudioDevicePropertyPreferredChannelsForStereo: {
        UInt32 pair[2] = {1, 2};
        return put(o, pair, sizeof pair);
    }
    case kAudioDevicePropertyZeroTimeStampPeriod: PUT(UInt32, RING);
    }
    return kAudioHardwareUnknownPropertyError;
}

static OSStatus stream(AudioObjectID id, const AudioObjectPropertyAddress *a, Out *o) {
    switch (a->mSelector) {
    case kAudioObjectPropertyBaseClass: PUT(AudioClassID, kAudioObjectClassID);
    case kAudioObjectPropertyClass: PUT(AudioClassID, kAudioStreamClassID);
    case kAudioObjectPropertyOwner: PUT(AudioObjectID, DEVICE);
    case kAudioObjectPropertyOwnedObjects: return 0;
    case kAudioStreamPropertyIsActive: PUT(UInt32, 1);
    case kAudioStreamPropertyDirection: PUT(UInt32, id == MIC);
    case kAudioStreamPropertyTerminalType: PUT(UInt32, id == MIC ? kAudioStreamTerminalTypeMicrophone : kAudioStreamTerminalTypeLine);
    case kAudioStreamPropertyStartingChannel: PUT(UInt32, 1);
    case kAudioStreamPropertyLatency: PUT(UInt32, 0);
    case kAudioStreamPropertyVirtualFormat:
    case kAudioStreamPropertyPhysicalFormat: {
        AudioStreamBasicDescription f = format();
        return put(o, &f, sizeof f);
    }
    case kAudioStreamPropertyAvailableVirtualFormats:
    case kAudioStreamPropertyAvailablePhysicalFormats: {
        AudioStreamRangedDescription f = {format(), {RATE, RATE}};
        return put(o, &f, sizeof f);
    }
    }
    return kAudioHardwareUnknownPropertyError;
}

static OSStatus look(AudioObjectID id, const AudioObjectPropertyAddress *a, const void *qualifier, Out *o) {
    switch (id) {
    case PLUGIN: return plugin(a, qualifier, o);
    case DEVICE: return device(a, o);
    case MIC:
    case PLAY: return stream(id, a, o);
    }
    return kAudioHardwareBadObjectError;
}

static Boolean has(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a) {
    Out o = {0};
    return a && look(id, a, NULL, &o) == 0;
}

static Boolean is_format(AudioObjectPropertySelector s) {
    return s == kAudioStreamPropertyVirtualFormat || s == kAudioStreamPropertyPhysicalFormat;
}

static OSStatus settable(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a, Boolean *out) {
    if (!a || !out) return kAudioHardwareIllegalOperationError;
    Out o = {0};
    *out = (id == DEVICE && a->mSelector == kAudioDevicePropertyNominalSampleRate) || ((id == MIC || id == PLAY) && is_format(a->mSelector));
    return look(id, a, NULL, &o);
}

static OSStatus size(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a, UInt32 qn, const void *q, UInt32 *out) {
    if (!a || !out) return kAudioHardwareIllegalOperationError;
    Out o = {0};
    OSStatus e = look(id, a, qn ? q : NULL, &o);
    *out = o.size;
    return e;
}

static OSStatus get(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a, UInt32 qn, const void *q, UInt32 room, UInt32 *out, void *data) {
    if (!a || !out || !data) return kAudioHardwareIllegalOperationError;
    Out o = {.data = data, .room = room};
    OSStatus e = look(id, a, qn ? q : NULL, &o);
    *out = o.size;
    // Lists may be cut short, single values may not.
    return e ? e : o.cut && !o.size ? kAudioHardwareBadPropertySizeError : 0;
}

/// There's one format, so the only thing anyone can do is ask for it again.
static OSStatus set(AudioServerPlugInDriverRef d, AudioObjectID id, pid_t pid, const AudioObjectPropertyAddress *a, UInt32 qn, const void *q, UInt32 n, const void *data) {
    if (!a || !data) return kAudioHardwareIllegalOperationError;
    if (id == DEVICE && a->mSelector == kAudioDevicePropertyNominalSampleRate) {
        if (n != sizeof(Float64)) return kAudioHardwareBadPropertySizeError;
        return *(const Float64 *)data == RATE ? 0 : kAudioDeviceUnsupportedFormatError;
    }
    if ((id == MIC || id == PLAY) && is_format(a->mSelector)) {
        if (n != sizeof(AudioStreamBasicDescription)) return kAudioHardwareBadPropertySizeError;
        AudioStreamBasicDescription f = format();
        return memcmp(data, &f, sizeof f) == 0 ? 0 : kAudioDeviceUnsupportedFormatError;
    }
    return kAudioHardwareUnknownPropertyError;
}

// ---- Sound ----

static OSStatus start(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client) {
    if (id != DEVICE) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&lock);
    if (running++ == 0) {
        atomic_store(&from, 0);
        atomic_store(&until, 0);
        atomic_store(&anchor, mach_absolute_time());
    }
    pthread_mutex_unlock(&lock);
    return 0;
}

static OSStatus stop(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client) {
    if (id != DEVICE) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&lock);
    if (running) running--;
    pthread_mutex_unlock(&lock);
    return 0;
}

/// There's no hardware to keep time, so the Mac's own clock does: when did the ring last wrap?
static OSStatus timestamp(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client, Float64 *sample, UInt64 *host, UInt64 *seed) {
    if (id != DEVICE) return kAudioHardwareBadObjectError;
    UInt64 start = atomic_load(&anchor);
    Float64 lap = ticks_per_frame * RING;
    UInt64 laps = (UInt64)((mach_absolute_time() - start) / lap);
    *sample = (Float64)laps * RING;
    *host = start + (UInt64)(laps * lap);
    *seed = 1;
    return 0;
}

static OSStatus will_do(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client, UInt32 op, Boolean *will, Boolean *in_place) {
    if (will) *will = op == kAudioServerPlugInIOOperationReadInput || op == kAudioServerPlugInIOOperationWriteMix;
    if (in_place) *in_place = true;
    return 0;
}

static OSStatus around(AudioServerPlugInDriverRef d, AudioObjectID id, UInt32 client, UInt32 op, UInt32 frames, const AudioServerPlugInIOCycleInfo *cycle) {
    return 0;
}

static OSStatus do_io(AudioServerPlugInDriverRef d, AudioObjectID id, AudioObjectID stream, UInt32 client, UInt32 op, UInt32 frames, const AudioServerPlugInIOCycleInfo *cycle, void *main, void *second) {
    Float32 *buf = main;
    if (!buf || frames > RING) return 0;
    if (op == kAudioServerPlugInIOOperationWriteMix) {
        SInt64 at = (SInt64)cycle->mOutputTime.mSampleTime;
        // After a gap the ring still holds old sound, so start counting afresh.
        if (at != atomic_load(&until)) atomic_store(&from, at);
        for (UInt32 i = 0; i < frames; i++)
            memcpy(&ring[((UInt64)(at + i) % RING) * CHANNELS], &buf[i * CHANNELS], CHANNELS * sizeof(Float32));
        atomic_store(&until, at + frames);
    } else if (op == kAudioServerPlugInIOOperationReadInput) {
        SInt64 at = (SInt64)cycle->mInputTime.mSampleTime;
        SInt64 end = atomic_load(&until), begin = atomic_load(&from);
        if (begin < end - RING) begin = end - RING;
        for (UInt32 i = 0; i < frames; i++) {
            SInt64 t = at + i;
            if (t >= begin && t < end)
                memcpy(&buf[i * CHANNELS], &ring[((UInt64)t % RING) * CHANNELS], CHANNELS * sizeof(Float32));
            else
                memset(&buf[i * CHANNELS], 0, CHANNELS * sizeof(Float32));
        }
    }
    return 0;
}

// ---- Plumbing ----

static OSStatus initialize(AudioServerPlugInDriverRef d, AudioServerPlugInHostRef host) {
    struct mach_timebase_info t;
    mach_timebase_info(&t);
    ticks_per_frame = 1e9 * t.denom / t.numer / RATE;
    return 0;
}

static OSStatus create(AudioServerPlugInDriverRef d, CFDictionaryRef desc, const AudioServerPlugInClientInfo *c, AudioObjectID *out) {
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus destroy(AudioServerPlugInDriverRef d, AudioObjectID id) {
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus client(AudioServerPlugInDriverRef d, AudioObjectID id, const AudioServerPlugInClientInfo *c) {
    return 0;
}

static OSStatus change(AudioServerPlugInDriverRef d, AudioObjectID id, UInt64 action, void *info) {
    return 0;
}

static ULONG retain(void *d) {
    return ++refs;
}

static ULONG release(void *d) {
    return --refs;
}

static HRESULT query(void *d, REFIID iid, LPVOID *out) {
    CFUUIDRef asked = CFUUIDCreateFromUUIDBytes(NULL, iid);
    Boolean ok = CFEqual(asked, IUnknownUUID) || CFEqual(asked, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(asked);
    if (!ok) return E_NOINTERFACE;
    retain(d);
    *out = &driver;
    return S_OK;
}

static AudioServerPlugInDriverInterface vtable = {
    .QueryInterface = query,
    .AddRef = retain,
    .Release = release,
    .Initialize = initialize,
    .CreateDevice = create,
    .DestroyDevice = destroy,
    .AddDeviceClient = client,
    .RemoveDeviceClient = client,
    .PerformDeviceConfigurationChange = change,
    .AbortDeviceConfigurationChange = change,
    .HasProperty = has,
    .IsPropertySettable = settable,
    .GetPropertyDataSize = size,
    .GetPropertyData = get,
    .SetPropertyData = set,
    .StartIO = start,
    .StopIO = stop,
    .GetZeroTimeStamp = timestamp,
    .WillDoIOOperation = will_do,
    .BeginIOOperation = around,
    .DoIOOperation = do_io,
    .EndIOOperation = around,
};

/// Named in Info.plist.
__attribute__((visibility("default"))) void *voxlan_microphone(CFAllocatorRef allocator, CFUUIDRef type) {
    return CFEqual(type, kAudioServerPlugInTypeUUID) ? &driver : NULL;
}
