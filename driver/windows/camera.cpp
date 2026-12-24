// A webcam called voxlan, for programs on Windows to pick. They load this into themselves, and it
// passes on the pictures voxlan leaves in shared memory, see src/camera/windows_webcam.rs.
//
// DirectShow, because everything reads that and it needs neither a driver nor an administrator.

#include <windows.h>
#include <dshow.h>
#include <dvdmedia.h>
#include <new>

// {6B1C3A52-7E0D-4B0B-9D0E-5C1F2A9E7D41}
static const GUID CLSID_Voxlan = {0x6b1c3a52, 0x7e0d, 0x4b0b, {0x9d, 0x0e, 0x5c, 0x1f, 0x2a, 0x9e, 0x7d, 0x41}};
static const GUID SUBTYPE_NV12 = {0x3231564e, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

// The same as in src/camera/windows_webcam.rs.
struct Shared {
    volatile LONG latest; // Which of the two is newer, plus one. Zero while there's nothing to see.
    volatile LONG width, height; // What the programs want, so voxlan can fit it.
    volatile LONG unused;
    volatile LONGLONG asked; // When one last did, in GetTickCount64's time.
    struct { volatile LONG width, height; } size[2];
    BYTE pad[24];
};
static const SIZE_T PICTURE = 1920 * 1088 * 3 / 2;
static const SIZE_T HEADER = 64;
static_assert(sizeof(Shared) == HEADER, "both sides count on this");

static const SIZE SIZES[] = {{1280, 720}, {1920, 1080}, {960, 540}, {640, 360}, {640, 480}};
static const int SIZE_COUNT = sizeof SIZES / sizeof *SIZES;
static const LONGLONG FASTEST = 10000000 / 60, SLOWEST = 10000000 / 5;
static const int KINDS = SIZE_COUNT * 4; // NV12 and YUY2, at 30 and 60 a second

static volatile LONG objects;

static bool nv12(const AM_MEDIA_TYPE &t) { return t.subtype == SUBTYPE_NV12; }
static VIDEOINFOHEADER *info(const AM_MEDIA_TYPE &t) { return (VIDEOINFOHEADER *)t.pbFormat; }
static LONGLONG clamp(LONGLONG v, LONGLONG a, LONGLONG b) { return v < a ? a : v > b ? b : v; }

static void release(AM_MEDIA_TYPE &t) {
    CoTaskMemFree(t.pbFormat);
    t.pbFormat = nullptr;
    t.cbFormat = 0;
}

static HRESULT copy(AM_MEDIA_TYPE &to, const AM_MEDIA_TYPE &from) {
    to = from;
    to.pUnk = nullptr;
    to.pbFormat = (BYTE *)CoTaskMemAlloc(from.cbFormat);
    if (!to.pbFormat) return E_OUTOFMEMORY;
    memcpy(to.pbFormat, from.pbFormat, from.cbFormat);
    return S_OK;
}

static HRESULT fresh(AM_MEDIA_TYPE **out, const AM_MEDIA_TYPE &from) {
    *out = (AM_MEDIA_TYPE *)CoTaskMemAlloc(sizeof(AM_MEDIA_TYPE));
    if (!*out) return E_OUTOFMEMORY;
    HRESULT r = copy(**out, from);
    if (FAILED(r)) {
        CoTaskMemFree(*out);
        *out = nullptr;
    }
    return r;
}

static HRESULT make(AM_MEDIA_TYPE &t, int kind) {
    SIZE size = SIZES[kind / 4];
    bool yuy2 = kind & 1, fast = kind & 2;
    VIDEOINFOHEADER v = {};
    v.AvgTimePerFrame = 10000000 / (fast ? 60 : 30);
    v.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    v.bmiHeader.biWidth = size.cx;
    v.bmiHeader.biHeight = size.cy;
    v.bmiHeader.biPlanes = 1;
    v.bmiHeader.biBitCount = yuy2 ? 16 : 12;
    v.bmiHeader.biCompression = yuy2 ? MAKEFOURCC('Y', 'U', 'Y', '2') : MAKEFOURCC('N', 'V', '1', '2');
    v.bmiHeader.biSizeImage = size.cx * size.cy * v.bmiHeader.biBitCount / 8;
    v.dwBitRate = v.bmiHeader.biSizeImage * 8 * (fast ? 60 : 30);
    AM_MEDIA_TYPE from = {};
    from.majortype = MEDIATYPE_Video;
    from.subtype = yuy2 ? MEDIASUBTYPE_YUY2 : SUBTYPE_NV12;
    from.bFixedSizeSamples = TRUE;
    from.lSampleSize = v.bmiHeader.biSizeImage;
    from.formattype = FORMAT_VideoInfo;
    from.cbFormat = sizeof v;
    from.pbFormat = (BYTE *)&v;
    return copy(t, from);
}

// One of ours, at whatever speed.
static bool fits(const AM_MEDIA_TYPE *t) {
    if (!t || t->majortype != MEDIATYPE_Video || t->formattype != FORMAT_VideoInfo || !t->pbFormat || t->cbFormat < sizeof(VIDEOINFOHEADER)) return false;
    if (t->subtype != MEDIASUBTYPE_YUY2 && !nv12(*t)) return false;
    const BITMAPINFOHEADER &b = info(*t)->bmiHeader;
    for (int i = 0; i < SIZE_COUNT; i++)
        if (b.biWidth == SIZES[i].cx && b.biHeight == SIZES[i].cy) return true;
    return false;
}

/// The pictures. Belongs to one thread.
class Film {
    HANDLE map = nullptr;
    BYTE *view = nullptr;
    ULONGLONG looked = 0;

public:
    ~Film() {
        if (view) UnmapViewOfFile(view);
        if (map) CloseHandle(map);
    }

    Shared *open() {
        ULONGLONG now = GetTickCount64();
        if (!view && now - looked >= 500) {
            looked = now;
            map = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, L"Local\\voxlan-camera");
            if (map) view = (BYTE *)MapViewOfFile(map, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, HEADER + 2 * PICTURE);
            if (map && !view) {
                CloseHandle(map);
                map = nullptr;
            }
        }
        return (Shared *)view;
    }

    // Leaves it black if there's nothing to show.
    void paint(BYTE *out, int width, int height, bool flat) {
        const BYTE *from = nullptr;
        int w = 0, h = 0;
        if (Shared *s = open()) {
            s->width = width;
            s->height = height;
            s->asked = (LONGLONG)GetTickCount64();
            LONG latest = s->latest;
            if (latest == 1 || latest == 2) {
                w = s->size[latest - 1].width;
                h = s->size[latest - 1].height;
                if (w > 0 && h > 0 && w <= 1920 && h <= 1920 && (SIZE_T)w * h * 3 / 2 <= PICTURE) from = view + HEADER + (latest - 1) * PICTURE;
            }
        }
        if (flat && from && w == width && h == height) {
            memcpy(out, from, (SIZE_T)w * h * 3 / 2);
            return;
        }
        // Another program wants another size, or this one only just said so.
        for (int y = 0; y < height; y++) {
            int sy = from ? y * h / height : 0;
            const BYTE *light = from + sy * w, *color = from + (SIZE_T)w * h + (sy / 2) * w;
            for (int x = 0; x < width; x++) {
                int sx = from ? x * w / width : 0;
                BYTE l = from ? light[sx] : 16, c = from ? color[(sx & ~1) + (x & 1)] : 128;
                if (!flat) {
                    out[(y * width + x) * 2] = l;
                    out[(y * width + x) * 2 + 1] = c;
                } else {
                    out[y * width + x] = l;
                    if (!(y & 1)) out[width * height + y / 2 * width + x] = c;
                }
            }
        }
    }
};

template <class I, class Item> class Enum : public I {
    volatile LONG refs = 1;

protected:
    ULONG at = 0, count;
    explicit Enum(ULONG count) : count(count) { InterlockedIncrement(&objects); }
    virtual ~Enum() { InterlockedDecrement(&objects); }
    virtual HRESULT get(ULONG i, Item *out) = 0;

public:
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out) return E_POINTER;
        *out = id == IID_IUnknown || id == __uuidof(I) ? this : nullptr;
        if (!*out) return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return InterlockedIncrement(&refs); }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG left = InterlockedDecrement(&refs);
        if (!left) delete this;
        return left;
    }
    STDMETHODIMP Next(ULONG want, Item *out, ULONG *got) override {
        if (!out || (!got && want != 1)) return E_POINTER;
        ULONG n = 0;
        while (n < want && at < count && SUCCEEDED(get(at, out + n))) n++, at++;
        if (got) *got = n;
        return n == want ? S_OK : S_FALSE;
    }
    STDMETHODIMP Skip(ULONG n) override {
        at = n > count - at ? count : at + n;
        return at < count ? S_OK : S_FALSE;
    }
    STDMETHODIMP Reset() override {
        at = 0;
        return S_OK;
    }
};

class Types : public Enum<IEnumMediaTypes, AM_MEDIA_TYPE *> {
    // What a program asked for comes first, since many just take that.
    AM_MEDIA_TYPE first;
    HRESULT get(ULONG i, AM_MEDIA_TYPE **out) override {
        if (i == 0) return fresh(out, first);
        AM_MEDIA_TYPE t;
        HRESULT r = make(t, i - 1);
        if (FAILED(r)) return r;
        r = fresh(out, t);
        release(t);
        return r;
    }

public:
    explicit Types(const AM_MEDIA_TYPE &now) : Enum(KINDS + 1) { copy(first, now); }
    ~Types() override { release(first); }
    STDMETHODIMP Clone(IEnumMediaTypes **out) override {
        if (!out) return E_POINTER;
        Types *t = new (std::nothrow) Types(first);
        if (t) t->at = at;
        *out = t;
        return t ? S_OK : E_OUTOFMEMORY;
    }
};

class Pins : public Enum<IEnumPins, IPin *> {
    IPin *pin;
    HRESULT get(ULONG, IPin **out) override {
        pin->AddRef();
        *out = pin;
        return S_OK;
    }

public:
    explicit Pins(IPin *pin) : Enum(1), pin(pin) { pin->AddRef(); }
    ~Pins() override { pin->Release(); }
    STDMETHODIMP Clone(IEnumPins **out) override {
        if (!out) return E_POINTER;
        Pins *p = new (std::nothrow) Pins(pin);
        if (p) p->at = at;
        *out = p;
        return p ? S_OK : E_OUTOFMEMORY;
    }
};

struct Lock {
    CRITICAL_SECTION &c;
    explicit Lock(CRITICAL_SECTION &c) : c(c) { EnterCriticalSection(&c); }
    ~Lock() { LeaveCriticalSection(&c); }
};

class Camera;

/// The camera's only way out. Lives and dies with it.
class Pin : public IPin, public IAMStreamConfig, public IKsPropertySet {
    friend class Camera;
    Camera *camera;
    CRITICAL_SECTION lock;
    AM_MEDIA_TYPE now;
    IPin *peer = nullptr;
    IMemInputPin *input = nullptr;
    IMemAllocator *buffers = nullptr;
    HANDLE thread = nullptr, stop;

    explicit Pin(Camera *c) : camera(c) {
        InitializeCriticalSection(&lock);
        stop = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        make(now, 0);
    }
    ~Pin() {
        part();
        release(now);
        CloseHandle(stop);
        DeleteCriticalSection(&lock);
    }

    void part() {
        if (buffers) buffers->Release();
        if (input) input->Release();
        if (peer) peer->Release();
        buffers = nullptr;
        input = nullptr;
        peer = nullptr;
    }

    HRESULT offer(IPin *to, const AM_MEDIA_TYPE &t) {
        AM_MEDIA_TYPE before = now;
        if (FAILED(copy(now, t))) {
            now = before;
            return E_OUTOFMEMORY;
        }
        // Set first, because the other end may ask right away.
        peer = to;
        peer->AddRef();
        HRESULT r = to->ReceiveConnection(this, &now);
        if (SUCCEEDED(r)) {
            r = to->QueryInterface(IID_IMemInputPin, (void **)&input);
            if (SUCCEEDED(r)) r = allocate();
            if (FAILED(r)) to->Disconnect();
        }
        if (FAILED(r)) {
            part();
            release(now);
            now = before;
            return r;
        }
        release(before);
        return S_OK;
    }

    HRESULT allocate() {
        if (FAILED(input->GetAllocator(&buffers)) || !buffers) {
            HRESULT r = CoCreateInstance(CLSID_MemoryAllocator, nullptr, CLSCTX_INPROC_SERVER, IID_IMemAllocator, (void **)&buffers);
            if (FAILED(r)) return r;
        }
        ALLOCATOR_PROPERTIES want = {}, got = {};
        input->GetAllocatorRequirements(&want);
        want.cBuffers = max(want.cBuffers, 3);
        want.cbBuffer = max(want.cbBuffer, (long)info(now)->bmiHeader.biSizeImage);
        want.cbAlign = max(want.cbAlign, 1);
        HRESULT r = buffers->SetProperties(&want, &got);
        if (FAILED(r)) return r;
        if (got.cbBuffer < (long)info(now)->bmiHeader.biSizeImage) return E_FAIL;
        return input->NotifyAllocator(buffers, FALSE);
    }

    void start();
    void end();
    void film();
    static DWORD WINAPI film(void *p) {
        // Someone's sound may be waiting behind the pictures.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        ((Pin *)p)->film();
        CoUninitialize();
        return 0;
    }

public:
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out) return E_POINTER;
        if (id == IID_IUnknown || id == IID_IPin) *out = static_cast<IPin *>(this);
        else if (id == IID_IAMStreamConfig) *out = static_cast<IAMStreamConfig *>(this);
        else if (id == __uuidof(IKsPropertySet)) *out = static_cast<IKsPropertySet *>(this);
        else {
            *out = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;

    // IPin
    STDMETHODIMP Connect(IPin *to, const AM_MEDIA_TYPE *t) override;
    STDMETHODIMP ReceiveConnection(IPin *, const AM_MEDIA_TYPE *) override { return E_UNEXPECTED; }
    STDMETHODIMP Disconnect() override;
    STDMETHODIMP ConnectedTo(IPin **out) override {
        if (!out) return E_POINTER;
        Lock l(lock);
        *out = peer;
        if (!peer) return VFW_E_NOT_CONNECTED;
        peer->AddRef();
        return S_OK;
    }
    STDMETHODIMP ConnectionMediaType(AM_MEDIA_TYPE *out) override {
        if (!out) return E_POINTER;
        Lock l(lock);
        if (peer) return copy(*out, now);
        ZeroMemory(out, sizeof *out);
        return VFW_E_NOT_CONNECTED;
    }
    STDMETHODIMP QueryPinInfo(PIN_INFO *out) override;
    STDMETHODIMP QueryDirection(PIN_DIRECTION *out) override {
        if (!out) return E_POINTER;
        *out = PINDIR_OUTPUT;
        return S_OK;
    }
    STDMETHODIMP QueryId(LPWSTR *out) override {
        if (!out) return E_POINTER;
        *out = (LPWSTR)CoTaskMemAlloc(sizeof L"Capture");
        if (!*out) return E_OUTOFMEMORY;
        memcpy(*out, L"Capture", sizeof L"Capture");
        return S_OK;
    }
    STDMETHODIMP QueryAccept(const AM_MEDIA_TYPE *t) override { return fits(t) ? S_OK : S_FALSE; }
    STDMETHODIMP EnumMediaTypes(IEnumMediaTypes **out) override {
        if (!out) return E_POINTER;
        Lock l(lock);
        *out = new (std::nothrow) Types(now);
        return *out ? S_OK : E_OUTOFMEMORY;
    }
    STDMETHODIMP QueryInternalConnections(IPin **, ULONG *) override { return E_NOTIMPL; }
    STDMETHODIMP EndOfStream() override { return E_UNEXPECTED; }
    STDMETHODIMP BeginFlush() override { return E_UNEXPECTED; }
    STDMETHODIMP EndFlush() override { return E_UNEXPECTED; }
    STDMETHODIMP NewSegment(REFERENCE_TIME, REFERENCE_TIME, double) override { return E_UNEXPECTED; }

    // IAMStreamConfig
    STDMETHODIMP SetFormat(AM_MEDIA_TYPE *t) override;
    STDMETHODIMP GetFormat(AM_MEDIA_TYPE **out) override {
        if (!out) return E_POINTER;
        Lock l(lock);
        return fresh(out, now);
    }
    STDMETHODIMP GetNumberOfCapabilities(int *count, int *size) override {
        if (!count || !size) return E_POINTER;
        *count = KINDS;
        *size = sizeof(VIDEO_STREAM_CONFIG_CAPS);
        return S_OK;
    }
    STDMETHODIMP GetStreamCaps(int i, AM_MEDIA_TYPE **out, BYTE *caps) override {
        if (!out || !caps) return E_POINTER;
        if (i < 0) return E_INVALIDARG;
        if (i >= KINDS) return S_FALSE;
        AM_MEDIA_TYPE t;
        HRESULT r = make(t, i);
        if (FAILED(r)) return r;
        SIZE size = SIZES[i / 4];
        LONG bits = info(t)->bmiHeader.biSizeImage * 8;
        VIDEO_STREAM_CONFIG_CAPS *c = (VIDEO_STREAM_CONFIG_CAPS *)caps;
        ZeroMemory(c, sizeof *c);
        c->guid = FORMAT_VideoInfo;
        c->InputSize = c->MinCroppingSize = c->MaxCroppingSize = c->MinOutputSize = c->MaxOutputSize = size;
        c->MinFrameInterval = info(t)->AvgTimePerFrame;
        c->MaxFrameInterval = SLOWEST;
        c->MinBitsPerSecond = bits * 5;
        c->MaxBitsPerSecond = info(t)->dwBitRate;
        r = fresh(out, t);
        release(t);
        return r;
    }

    // IKsPropertySet, which is how programs tell a camera's picture from its preview.
    STDMETHODIMP Set(REFGUID, DWORD, void *, DWORD, void *, DWORD) override { return E_NOTIMPL; }
    STDMETHODIMP Get(REFGUID set, DWORD id, void *, DWORD, void *out, DWORD size, DWORD *got) override {
        if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
        if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
        if (got) *got = sizeof(GUID);
        if (!out) return got ? S_OK : E_POINTER;
        if (size < sizeof(GUID)) return E_UNEXPECTED;
        *(GUID *)out = PIN_CATEGORY_CAPTURE;
        return S_OK;
    }
    STDMETHODIMP QuerySupported(REFGUID set, DWORD id, DWORD *how) override {
        if (set != AMPROPSETID_Pin) return E_PROP_SET_UNSUPPORTED;
        if (id != AMPROPERTY_PIN_CATEGORY) return E_PROP_ID_UNSUPPORTED;
        if (how) *how = KSPROPERTY_SUPPORT_GET;
        return S_OK;
    }
};

class Camera : public IBaseFilter, public IAMFilterMiscFlags {
    friend class Pin;
    volatile LONG refs = 1;
    volatile LONG state = State_Stopped;
    REFERENCE_TIME began = 0;
    IReferenceClock *clock = nullptr;
    IFilterGraph *graph = nullptr; // Not ours to keep: it holds on to us.
    WCHAR name[MAX_FILTER_NAME] = L"voxlan";
    Pin pin{this};

    ~Camera() {
        pin.end();
        if (clock) clock->Release();
        InterlockedDecrement(&objects);
    }

public:
    Camera() { InterlockedIncrement(&objects); }

    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out) return E_POINTER;
        if (id == IID_IUnknown || id == IID_IPersist || id == IID_IMediaFilter || id == IID_IBaseFilter) *out = static_cast<IBaseFilter *>(this);
        else if (id == IID_IAMFilterMiscFlags) *out = static_cast<IAMFilterMiscFlags *>(this);
        else {
            *out = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return InterlockedIncrement(&refs); }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG left = InterlockedDecrement(&refs);
        if (!left) delete this;
        return left;
    }

    STDMETHODIMP GetClassID(CLSID *out) override {
        if (!out) return E_POINTER;
        *out = CLSID_Voxlan;
        return S_OK;
    }
    STDMETHODIMP Stop() override {
        pin.end();
        state = State_Stopped;
        return S_OK;
    }
    STDMETHODIMP Pause() override {
        if (state == State_Stopped) pin.start();
        state = State_Paused;
        return S_OK;
    }
    STDMETHODIMP Run(REFERENCE_TIME start) override {
        if (state == State_Stopped) pin.start();
        began = start;
        state = State_Running;
        return S_OK;
    }
    STDMETHODIMP GetState(DWORD, FILTER_STATE *out) override {
        if (!out) return E_POINTER;
        *out = (FILTER_STATE)state;
        // Like any live camera, there's nothing to see before it runs.
        return state == State_Paused ? VFW_S_CANT_CUE : S_OK;
    }
    STDMETHODIMP SetSyncSource(IReferenceClock *c) override {
        Lock l(pin.lock);
        if (c) c->AddRef();
        if (clock) clock->Release();
        clock = c;
        return S_OK;
    }
    STDMETHODIMP GetSyncSource(IReferenceClock **out) override {
        if (!out) return E_POINTER;
        Lock l(pin.lock);
        *out = clock;
        if (clock) clock->AddRef();
        return S_OK;
    }
    STDMETHODIMP EnumPins(IEnumPins **out) override {
        if (!out) return E_POINTER;
        *out = new (std::nothrow) Pins(&pin);
        return *out ? S_OK : E_OUTOFMEMORY;
    }
    STDMETHODIMP FindPin(LPCWSTR id, IPin **out) override {
        if (!out || !id) return E_POINTER;
        *out = lstrcmpW(id, L"Capture") ? nullptr : &pin;
        if (!*out) return VFW_E_NOT_FOUND;
        AddRef();
        return S_OK;
    }
    STDMETHODIMP QueryFilterInfo(FILTER_INFO *out) override {
        if (!out) return E_POINTER;
        lstrcpynW(out->achName, name, MAX_FILTER_NAME);
        out->pGraph = graph;
        if (graph) graph->AddRef();
        return S_OK;
    }
    STDMETHODIMP JoinFilterGraph(IFilterGraph *g, LPCWSTR n) override {
        graph = g;
        if (n) lstrcpynW(name, n, MAX_FILTER_NAME);
        return S_OK;
    }
    STDMETHODIMP QueryVendorInfo(LPWSTR *) override { return E_NOTIMPL; }
    STDMETHODIMP_(ULONG) GetMiscFlags() override { return AM_FILTER_MISC_FLAGS_IS_SOURCE; }
};

ULONG Pin::AddRef() { return camera->AddRef(); }
ULONG Pin::Release() { return camera->Release(); }

HRESULT Pin::Connect(IPin *to, const AM_MEDIA_TYPE *t) {
    if (!to) return E_POINTER;
    Lock l(lock);
    if (peer) return VFW_E_ALREADY_CONNECTED;
    if (camera->state != State_Stopped) return VFW_E_NOT_STOPPED;
    if (t && t->majortype != GUID_NULL && t->subtype != GUID_NULL && t->formattype != GUID_NULL) return fits(t) ? offer(to, *t) : VFW_E_TYPE_NOT_ACCEPTED;
    AM_MEDIA_TYPE first;
    if (SUCCEEDED(copy(first, now))) {
        HRESULT r = !t || t->subtype == GUID_NULL || t->subtype == first.subtype ? offer(to, first) : E_FAIL;
        release(first);
        if (SUCCEEDED(r)) return r;
    }
    for (int i = 0; i < KINDS; i++) {
        AM_MEDIA_TYPE k;
        if (FAILED(make(k, i))) continue;
        HRESULT r = !t || t->subtype == GUID_NULL || t->subtype == k.subtype ? offer(to, k) : E_FAIL;
        release(k);
        if (SUCCEEDED(r)) return r;
    }
    return VFW_E_NO_ACCEPTABLE_TYPES;
}

HRESULT Pin::Disconnect() {
    Lock l(lock);
    if (camera->state != State_Stopped) return VFW_E_NOT_STOPPED;
    if (!peer) return S_FALSE;
    part();
    return S_OK;
}

HRESULT Pin::QueryPinInfo(PIN_INFO *out) {
    if (!out) return E_POINTER;
    out->pFilter = camera;
    camera->AddRef();
    out->dir = PINDIR_OUTPUT;
    lstrcpynW(out->achName, L"Capture", MAX_PIN_NAME);
    return S_OK;
}

HRESULT Pin::SetFormat(AM_MEDIA_TYPE *t) {
    if (!t) return E_POINTER;
    if (!fits(t)) return VFW_E_INVALIDMEDIATYPE;
    Lock l(lock);
    if (camera->state != State_Stopped) return VFW_E_NOT_STOPPED;
    AM_MEDIA_TYPE next;
    HRESULT r = copy(next, *t);
    if (FAILED(r)) return r;
    if (peer && peer->QueryAccept(t) != S_OK) {
        release(next);
        return VFW_E_INVALIDMEDIATYPE;
    }
    info(next)->AvgTimePerFrame = clamp(info(next)->AvgTimePerFrame, FASTEST, SLOWEST);
    info(next)->bmiHeader.biSizeImage = info(next)->bmiHeader.biWidth * info(next)->bmiHeader.biHeight * (nv12(next) ? 3 : 4) / 2;
    release(now);
    now = next;
    if (peer && camera->graph) return camera->graph->Reconnect(this);
    return S_OK;
}

void Pin::start() {
    Lock l(lock);
    if (!input || thread) return;
    buffers->Commit();
    ResetEvent(stop);
    thread = CreateThread(nullptr, 0, film, this, 0, nullptr);
}

void Pin::end() {
    HANDLE t;
    {
        Lock l(lock);
        t = thread;
        thread = nullptr;
        SetEvent(stop);
        // Lets go of a thread waiting for a buffer.
        if (buffers) buffers->Decommit();
    }
    if (t) {
        WaitForSingleObject(t, INFINITE);
        CloseHandle(t);
    }
}

void Pin::film() {
    Film film;
    // None of this changes before the thread has ended.
    LONGLONG pause = clamp(info(now)->AvgTimePerFrame, FASTEST, SLOWEST);
    int width = info(now)->bmiHeader.biWidth, height = info(now)->bmiHeader.biHeight;
    long size = info(now)->bmiHeader.biSizeImage;
    LARGE_INTEGER ticks, t;
    QueryPerformanceFrequency(&ticks);
    auto clock = [&] {
        QueryPerformanceCounter(&t);
        return t.QuadPart / ticks.QuadPart * 10000000 + t.QuadPart % ticks.QuadPart * 10000000 / ticks.QuadPart;
    };
    LONGLONG next = clock(), began = -1, last = -1;
    bool first = true;
    HANDLE timer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (!timer) timer = CreateWaitableTimerW(nullptr, FALSE, nullptr);
    HANDLE either[] = {stop, timer};
    for (;;) {
        next += pause;
        LONGLONG now = clock();
        if (next < now) next = now; // Fell behind, and hurrying wouldn't help.
        LARGE_INTEGER due;
        due.QuadPart = next > now ? now - next : -1;
        SetWaitableTimer(timer, &due, 0, nullptr, nullptr, FALSE);
        if (WaitForMultipleObjects(2, either, FALSE, INFINITE) == WAIT_OBJECT_0) break;
        if (camera->state != State_Running) continue;

        IMediaSample *sample = nullptr;
        if (FAILED(buffers->GetBuffer(&sample, nullptr, nullptr, 0)) || !sample) break;
        BYTE *out = nullptr;
        if (SUCCEEDED(sample->GetPointer(&out)) && sample->GetSize() >= size) {
            film.paint(out, width, height, nv12(this->now));
            REFERENCE_TIME start = 0;
            {
                Lock l(lock);
                if (camera->clock && SUCCEEDED(camera->clock->GetTime(&start))) start -= camera->began;
                else {
                    if (began < 0) began = clock();
                    start = clock() - began;
                }
            }
            if (start <= last) start = last + 1;
            last = start;
            REFERENCE_TIME finish = start + pause;
            sample->SetTime(&start, &finish);
            sample->SetActualDataLength(size);
            sample->SetSyncPoint(TRUE);
            sample->SetDiscontinuity(first);
            first = false;
            HRESULT r = input->Receive(sample);
            sample->Release();
            if (r != S_OK) break;
        } else {
            sample->Release();
            break;
        }
    }
    CloseHandle(timer);
}

class Factory : public IClassFactory {
public:
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out) return E_POINTER;
        *out = id == IID_IUnknown || id == IID_IClassFactory ? this : nullptr;
        return *out ? S_OK : E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return 2; }
    STDMETHODIMP_(ULONG) Release() override { return 1; }
    STDMETHODIMP CreateInstance(IUnknown *outer, REFIID id, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (outer) return CLASS_E_NOAGGREGATION;
        Camera *c = new (std::nothrow) Camera;
        if (!c) return E_OUTOFMEMORY;
        HRESULT r = c->QueryInterface(id, out);
        c->Release();
        return r;
    }
    STDMETHODIMP LockServer(BOOL on) override {
        on ? InterlockedIncrement(&objects) : InterlockedDecrement(&objects);
        return S_OK;
    }
};

static Factory factory;

STDAPI DllGetClassObject(REFCLSID clsid, REFIID id, void **out) {
    if (clsid != CLSID_Voxlan) return CLASS_E_CLASSNOTAVAILABLE;
    return factory.QueryInterface(id, out);
}

STDAPI DllCanUnloadNow() { return objects ? S_FALSE : S_OK; }

BOOL WINAPI DllMain(HMODULE m, DWORD why, void *) {
    if (why == DLL_PROCESS_ATTACH) DisableThreadLibraryCalls(m);
    return TRUE;
}
