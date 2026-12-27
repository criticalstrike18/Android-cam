#define WIN32_LEAN_AND_MEAN
#define NOMINMAX

#include "awc_mf_vcam.h"

#include <mfapi.h>
#include <mfidl.h>
#include <mferror.h>
#include <mfvirtualcamera.h>
#include <ks.h>
#include <ksmedia.h>
#include <ksproxy.h>
#include <propvarutil.h>
#include <cstdio>
#include <vector>
#include <cstring>
#include <algorithm>
#include <atomic>

static HMODULE g_hModule = nullptr;
static std::atomic<long> g_moduleLock{ 0 };

static inline void ModuleAddRef() { g_moduleLock.fetch_add(1, std::memory_order_relaxed); }
static inline void ModuleRelease() { g_moduleLock.fetch_sub(1, std::memory_order_relaxed); }

static HRESULT WriteRegStr(HKEY root, const wchar_t* subKey, const wchar_t* valueName, const wchar_t* data) {
    HKEY hKey = nullptr;
    LONG rc = RegCreateKeyExW(root, subKey, 0, nullptr, REG_OPTION_NON_VOLATILE, KEY_WRITE, nullptr, &hKey, nullptr);
    if (rc != ERROR_SUCCESS) return HRESULT_FROM_WIN32(rc);
    DWORD bytes = (DWORD)((wcslen(data) + 1) * sizeof(wchar_t));
    rc = RegSetValueExW(hKey, valueName, 0, REG_SZ, reinterpret_cast<const BYTE*>(data), bytes);
    RegCloseKey(hKey);
    return HRESULT_FROM_WIN32(rc);
}

static void SignalConsumerActive(bool active) {
    HANDLE h = CreateFileW(
        AWC_VCAM_CTRL_PIPE_NAME,
        GENERIC_WRITE,
        0,
        nullptr,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        nullptr
    );
    if (h == INVALID_HANDLE_VALUE) return;
    uint8_t msg = active ? 1u : 0u;
    DWORD written = 0;
    WriteFile(h, &msg, 1, &written, nullptr);
    CloseHandle(h);
}

// Fast SRWLock RAII guard
struct SrwGuard {
    SRWLOCK* lock;
    explicit SrwGuard(SRWLOCK* l) : lock(l) { AcquireSRWLockExclusive(lock); }
    ~SrwGuard() { ReleaseSRWLockExclusive(lock); }
};

template <typename T>
static inline void SafeRelease(T*& p) {
    if (p) { p->Release(); p = nullptr; }
}

// --- Background Named Pipe Receiver (Session 1 awc-gui.exe -> Session 0 FrameServer) ---

class PipeReceiver {
public:
    PipeReceiver() { InitializeSRWLock(&_lock); }
    ~PipeReceiver() { Stop(); }

    void Start() {
        bool expected = false;
        if (!_running.compare_exchange_strong(expected, true)) return;
        _thread = CreateThread(nullptr, 0, ThreadProc, this, 0, nullptr);
    }

    void Stop() {
        bool expected = true;
        if (!_running.compare_exchange_strong(expected, false)) return;
        HANDLE h = _pipe.exchange(INVALID_HANDLE_VALUE);
        if (h != INVALID_HANDLE_VALUE) {
            CancelIoEx(h, nullptr);
            CloseHandle(h);
        }
        if (_thread) {
            WaitForSingleObject(_thread, 1000);
            CloseHandle(_thread);
            _thread = nullptr;
        }
    }

    bool CopyLatest(uint32_t& outW, uint32_t& outH, std::vector<uint8_t>& dst) {
        AcquireSRWLockShared(&_lock);
        bool ok = _hasFrame && _w > 0 && _h > 0 && !_latest.empty();
        if (ok) {
            outW = _w;
            outH = _h;
            dst = _latest;
        }
        ReleaseSRWLockShared(&_lock);
        return ok;
    }

private:
    static DWORD WINAPI ThreadProc(LPVOID param) {
        reinterpret_cast<PipeReceiver*>(param)->Run();
        return 0;
    }

    bool ReadExact(HANDLE h, void* buf, DWORD len) {
        uint8_t* p = reinterpret_cast<uint8_t*>(buf);
        DWORD got = 0;
        while (got < len && _running.load(std::memory_order_relaxed)) {
            DWORD chunk = 0;
            if (!ReadFile(h, p + got, len - got, &chunk, nullptr) || chunk == 0) {
                return false;
            }
            got += chunk;
        }
        return got == len;
    }

    void Run() {
        std::vector<uint8_t> scratch;
        while (_running.load(std::memory_order_relaxed)) {
            HANDLE h = CreateFileW(
                AWC_VCAM_PIPE_NAME,
                GENERIC_READ,
                0,
                nullptr,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                nullptr
            );
            if (h == INVALID_HANDLE_VALUE) {
                Sleep(150);
                continue;
            }
            _pipe.store(h);

            while (_running.load(std::memory_order_relaxed)) {
                AwcFrameHeader hdr{};
                if (!ReadExact(h, &hdr, sizeof(hdr))) break;
                if (memcmp(hdr.magic, "AWCF", 4) != 0 || hdr.version != 1) break;
                if (hdr.width < 2 || hdr.height < 2 || hdr.width > AWC_MAX_DIM || hdr.height > AWC_MAX_DIM) break;
                if ((hdr.width & 1) || (hdr.height & 1)) break;

                size_t bytes = (size_t)hdr.width * (size_t)hdr.height * 3 / 2;
                if (bytes > AWC_MAX_NV12_BYTES) break;

                if (scratch.size() != bytes) scratch.resize(bytes);
                if (!ReadExact(h, scratch.data(), (DWORD)bytes)) break;

                {
                    SrwGuard g(&_lock);
                    _w = hdr.width;
                    _h = hdr.height;
                    _latest.swap(scratch);
                    _hasFrame = true;
                }
            }

            HANDLE prev = _pipe.exchange(INVALID_HANDLE_VALUE);
            if (prev != INVALID_HANDLE_VALUE) CloseHandle(prev);
        }
    }

    std::atomic<bool> _running{ false };
    std::atomic<HANDLE> _pipe{ INVALID_HANDLE_VALUE };
    HANDLE _thread = nullptr;
    SRWLOCK _lock;
    uint32_t _w = 0;
    uint32_t _h = 0;
    bool _hasFrame = false;
    std::vector<uint8_t> _latest;
};

static void WriteNv12Frame(
    uint8_t* dstY,
    uint8_t* dstUV,
    LONG dstStride,
    uint32_t dstW,
    uint32_t dstH,
    const uint8_t* srcNv12,
    uint32_t srcW,
    uint32_t srcH
) {
    if (!srcNv12 || srcW == 0 || srcH == 0) {
        // Dark neutral slate fallback when desktop sender is disconnected.
        for (uint32_t y = 0; y < dstH; y++) {
            memset(dstY + (size_t)y * dstStride, 16, dstW);
        }
        for (uint32_t y = 0; y < dstH / 2; y++) {
            memset(dstUV + (size_t)y * dstStride, 128, dstW);
        }
        return;
    }

    const uint8_t* srcY = srcNv12;
    const uint8_t* srcUV = srcNv12 + (size_t)srcW * srcH;

    if (srcW == dstW && srcH == dstH) {
        for (uint32_t y = 0; y < dstH; y++) {
            memcpy(dstY + (size_t)y * dstStride, srcY + (size_t)y * srcW, dstW);
        }
        for (uint32_t y = 0; y < dstH / 2; y++) {
            memcpy(dstUV + (size_t)y * dstStride, srcUV + (size_t)y * srcW, dstW);
        }
        return;
    }

    // Fixed-point bilinear scaler when app negotiates a different resolution than stream.
    struct LutEntry { uint32_t i0, i1, w1; };
    auto buildLut = [](uint32_t srcN, uint32_t dstN) {
        std::vector<LutEntry> lut(dstN);
        for (uint32_t i = 0; i < dstN; i++) {
            double pos = ((double)i + 0.5) * (double)srcN / (double)dstN - 0.5;
            if (pos < 0.0) pos = 0.0;
            uint32_t i0 = (uint32_t)pos;
            if (i0 >= srcN) i0 = srcN - 1;
            uint32_t i1 = (i0 + 1 < srcN) ? (i0 + 1) : i0;
            double frac = pos - (double)i0;
            if (frac < 0.0) frac = 0.0;
            if (frac > 1.0) frac = 1.0;
            lut[i] = { i0, i1, (uint32_t)(frac * 256.0 + 0.5) };
        }
        return lut;
    };

    auto xLutY = buildLut(srcW, dstW);
    auto yLutY = buildLut(srcH, dstH);
    for (uint32_t y = 0; y < dstH; y++) {
        const auto& ry = yLutY[y];
        uint32_t wy0 = 256 - ry.w1;
        const uint8_t* r0 = srcY + (size_t)ry.i0 * srcW;
        const uint8_t* r1 = srcY + (size_t)ry.i1 * srcW;
        uint8_t* dRow = dstY + (size_t)y * dstStride;
        for (uint32_t x = 0; x < dstW; x++) {
            const auto& rx = xLutY[x];
            uint32_t wx0 = 256 - rx.w1;
            uint32_t top = r0[rx.i0] * wx0 + r0[rx.i1] * rx.w1;
            uint32_t bot = r1[rx.i0] * wx0 + r1[rx.i1] * rx.w1;
            dRow[x] = (uint8_t)((top * wy0 + bot * ry.w1 + 32768) >> 16);
        }
    }

    uint32_t dstUvW = dstW / 2, srcUvW = srcW / 2;
    uint32_t dstUvH = dstH / 2, srcUvH = srcH / 2;
    auto xLutUV = buildLut(srcUvW, dstUvW);
    auto yLutUV = buildLut(srcUvH, dstUvH);
    for (uint32_t y = 0; y < dstUvH; y++) {
        const auto& ry = yLutUV[y];
        uint32_t wy0 = 256 - ry.w1;
        const uint8_t* r0 = srcUV + (size_t)ry.i0 * srcW;
        const uint8_t* r1 = srcUV + (size_t)ry.i1 * srcW;
        uint8_t* dRow = dstUV + (size_t)y * dstStride;
        for (uint32_t x = 0; x < dstUvW; x++) {
            const auto& rx = xLutUV[x];
            uint32_t wx0 = 256 - rx.w1;
            uint32_t i0 = rx.i0 * 2, i1 = rx.i1 * 2;
            uint32_t uTop = r0[i0] * wx0 + r0[i1] * rx.w1;
            uint32_t uBot = r1[i0] * wx0 + r1[i1] * rx.w1;
            uint32_t vTop = r0[i0 + 1] * wx0 + r0[i1 + 1] * rx.w1;
            uint32_t vBot = r1[i0 + 1] * wx0 + r1[i1 + 1] * rx.w1;
            dRow[x * 2] = (uint8_t)((uTop * wy0 + uBot * ry.w1 + 32768) >> 16);
            dRow[x * 2 + 1] = (uint8_t)((vTop * wy0 + vBot * ry.w1 + 32768) >> 16);
        }
    }
}

// Helper: delegate IMFAttributes methods to _attrs member
#define FORWARD_ATTRIBUTES(MEMBER) \
    STDMETHODIMP GetItem(REFGUID k, PROPVARIANT* v) override { return (MEMBER) ? (MEMBER)->GetItem(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetItemType(REFGUID k, MF_ATTRIBUTE_TYPE* t) override { return (MEMBER) ? (MEMBER)->GetItemType(k, t) : MF_E_SHUTDOWN; } \
    STDMETHODIMP CompareItem(REFGUID k, REFPROPVARIANT v, BOOL* r) override { return (MEMBER) ? (MEMBER)->CompareItem(k, v, r) : MF_E_SHUTDOWN; } \
    STDMETHODIMP Compare(IMFAttributes* t, MF_ATTRIBUTES_MATCH_TYPE m, BOOL* r) override { return (MEMBER) ? (MEMBER)->Compare(t, m, r) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetUINT32(REFGUID k, UINT32* v) override { return (MEMBER) ? (MEMBER)->GetUINT32(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetUINT64(REFGUID k, UINT64* v) override { return (MEMBER) ? (MEMBER)->GetUINT64(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetDouble(REFGUID k, double* v) override { return (MEMBER) ? (MEMBER)->GetDouble(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetGUID(REFGUID k, GUID* v) override { return (MEMBER) ? (MEMBER)->GetGUID(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetStringLength(REFGUID k, UINT32* l) override { return (MEMBER) ? (MEMBER)->GetStringLength(k, l) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetString(REFGUID k, LPWSTR s, UINT32 c, UINT32* l) override { return (MEMBER) ? (MEMBER)->GetString(k, s, c, l) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetAllocatedString(REFGUID k, LPWSTR* s, UINT32* l) override { return (MEMBER) ? (MEMBER)->GetAllocatedString(k, s, l) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetBlobSize(REFGUID k, UINT32* s) override { return (MEMBER) ? (MEMBER)->GetBlobSize(k, s) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetBlob(REFGUID k, UINT8* b, UINT32 bs, UINT32* s) override { return (MEMBER) ? (MEMBER)->GetBlob(k, b, bs, s) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetAllocatedBlob(REFGUID k, UINT8** b, UINT32* s) override { return (MEMBER) ? (MEMBER)->GetAllocatedBlob(k, b, s) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetUnknown(REFGUID k, REFIID i, LPVOID* p) override { return (MEMBER) ? (MEMBER)->GetUnknown(k, i, p) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetItem(REFGUID k, REFPROPVARIANT v) override { return (MEMBER) ? (MEMBER)->SetItem(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP DeleteItem(REFGUID k) override { return (MEMBER) ? (MEMBER)->DeleteItem(k) : MF_E_SHUTDOWN; } \
    STDMETHODIMP DeleteAllItems() override { return (MEMBER) ? (MEMBER)->DeleteAllItems() : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetUINT32(REFGUID k, UINT32 v) override { return (MEMBER) ? (MEMBER)->SetUINT32(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetUINT64(REFGUID k, UINT64 v) override { return (MEMBER) ? (MEMBER)->SetUINT64(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetDouble(REFGUID k, double v) override { return (MEMBER) ? (MEMBER)->SetDouble(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetGUID(REFGUID k, REFGUID v) override { return (MEMBER) ? (MEMBER)->SetGUID(k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetString(REFGUID k, LPCWSTR s) override { return (MEMBER) ? (MEMBER)->SetString(k, s) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetBlob(REFGUID k, const UINT8* b, UINT32 s) override { return (MEMBER) ? (MEMBER)->SetBlob(k, b, s) : MF_E_SHUTDOWN; } \
    STDMETHODIMP SetUnknown(REFGUID k, IUnknown* u) override { return (MEMBER) ? (MEMBER)->SetUnknown(k, u) : MF_E_SHUTDOWN; } \
    STDMETHODIMP LockStore() override { return (MEMBER) ? (MEMBER)->LockStore() : MF_E_SHUTDOWN; } \
    STDMETHODIMP UnlockStore() override { return (MEMBER) ? (MEMBER)->UnlockStore() : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetCount(UINT32* c) override { return (MEMBER) ? (MEMBER)->GetCount(c) : MF_E_SHUTDOWN; } \
    STDMETHODIMP GetItemByIndex(UINT32 i, GUID* k, PROPVARIANT* v) override { return (MEMBER) ? (MEMBER)->GetItemByIndex(i, k, v) : MF_E_SHUTDOWN; } \
    STDMETHODIMP CopyAllItems(IMFAttributes* d) override { return (MEMBER) ? (MEMBER)->CopyAllItems(d) : MF_E_SHUTDOWN; }

static HRESULT MakeNv12Type(UINT32 w, UINT32 h, IMFMediaType** ppType) {
    IMFMediaType* mt = nullptr;
    HRESULT hr = MFCreateMediaType(&mt);
    if (FAILED(hr)) return hr;
    mt->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    mt->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
    mt->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    mt->SetUINT32(MF_MT_ALL_SAMPLES_INDEPENDENT, TRUE);
    MFSetAttributeSize(mt, MF_MT_FRAME_SIZE, w, h);
    mt->SetUINT32(MF_MT_DEFAULT_STRIDE, w);
    MFSetAttributeRatio(mt, MF_MT_FRAME_RATE, 30, 1);
    MFSetAttributeRatio(mt, MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
    mt->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709);
    mt->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
    UINT64 sampleSize = (UINT64)w * h * 3 / 2;
    mt->SetUINT32(MF_MT_SAMPLE_SIZE, (UINT32)sampleSize);
    mt->SetUINT32(MF_MT_AVG_BITRATE, (UINT32)std::min<UINT64>(sampleSize * 8 * 30, 0xFFFFFFFFull));
    *ppType = mt;
    return S_OK;
}

class AwcMediaStream : public IMFMediaStream2, public IMFAttributes, public IKsControl {
public:
    AwcMediaStream() { InitializeSRWLock(&_lock); ModuleAddRef(); }
    ~AwcMediaStream() { ShutdownInternal(); ModuleRelease(); }

    HRESULT Initialize(IMFMediaSource* source, DWORD id, PipeReceiver* receiver) {
        _source = source;
        _source->AddRef();
        _receiver = receiver;

        HRESULT hr = MFCreateAttributes(&_attrs, 8);
        if (FAILED(hr)) return hr;
        _attrs->SetGUID(MF_DEVICESTREAM_STREAM_CATEGORY, PINNAME_VIDEO_CAPTURE);
        _attrs->SetUINT32(MF_DEVICESTREAM_STREAM_ID, id);
        _attrs->SetUINT32(MF_DEVICESTREAM_FRAMESERVER_SHARED, 1);
        _attrs->SetUINT32(MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color);

        hr = MFCreateEventQueue(&_queue);
        if (FAILED(hr)) return hr;

        // Landscape + portrait modes so rotated phones work upright in all MF apps.
        const UINT32 resList[6][2] = {
            {1920, 1080}, {3840, 2160}, {1280, 720},
            {1080, 1920}, {2160, 3840}, {720, 1280}
        };
        IMFMediaType* types[6] = {};
        for (int i = 0; i < 6; i++) {
            hr = MakeNv12Type(resList[i][0], resList[i][1], &types[i]);
            if (FAILED(hr)) {
                for (int j = 0; j < 6; j++) SafeRelease(types[j]);
                return hr;
            }
        }
        hr = MFCreateStreamDescriptor(id, 6, types, &_descriptor);
        if (SUCCEEDED(hr)) {
            IMFMediaTypeHandler* handler = nullptr;
            if (SUCCEEDED(_descriptor->GetMediaTypeHandler(&handler))) {
                handler->SetCurrentMediaType(types[0]);
                handler->Release();
            }
        }
        for (int i = 0; i < 6; i++) SafeRelease(types[i]);
        return hr;
    }

    HRESULT SetAllocator(IUnknown* unk) {
        if (!unk) return E_POINTER;
        SrwGuard g(&_lock);
        SafeRelease(_allocator);
        return unk->QueryInterface(IID_PPV_ARGS(&_allocator));
    }

    HRESULT Start(IMFMediaType* type) {
        SrwGuard g(&_lock);
        if (!_queue) return MF_E_SHUTDOWN;
        if (type) {
            UINT32 w = 0, h = 0;
            if (SUCCEEDED(MFGetAttributeSize(type, MF_MT_FRAME_SIZE, &w, &h)) && w > 0 && h > 0) {
                _width = w;
                _height = h;
            }
            if (_allocator) {
                _allocator->UninitializeSampleAllocator();
                HRESULT hr = _allocator->InitializeSampleAllocator(4, type);
                if (FAILED(hr)) return hr;
            }
        }
        _state = MF_STREAM_STATE_RUNNING;
        return _queue->QueueEventParamVar(MEStreamStarted, GUID_NULL, S_OK, nullptr);
    }

    HRESULT Stop() {
        SrwGuard g(&_lock);
        if (!_queue) return MF_E_SHUTDOWN;
        if (_allocator) _allocator->UninitializeSampleAllocator();
        _state = MF_STREAM_STATE_STOPPED;
        return _queue->QueueEventParamVar(MEStreamStopped, GUID_NULL, S_OK, nullptr);
    }

    void ShutdownInternal() {
        SrwGuard g(&_lock);
        if (_queue) { _queue->Shutdown(); SafeRelease(_queue); }
        SafeRelease(_allocator);
        SafeRelease(_descriptor);
        SafeRelease(_attrs);
        SafeRelease(_source);
    }

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IMFMediaEventGenerator || riid == IID_IMFMediaStream || riid == IID_IMFMediaStream2) {
            *ppv = static_cast<IMFMediaStream2*>(this);
        } else if (riid == IID_IMFAttributes) {
            *ppv = static_cast<IMFAttributes*>(this);
        } else if (riid == __uuidof(IKsControl)) {
            *ppv = static_cast<IKsControl*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return _refs.fetch_add(1) + 1; }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG r = _refs.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return r;
    }

    FORWARD_ATTRIBUTES(_attrs)

    // IMFMediaEventGenerator
    STDMETHODIMP BeginGetEvent(IMFAsyncCallback* cb, IUnknown* st) override {
        SrwGuard g(&_lock); return _queue ? _queue->BeginGetEvent(cb, st) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP EndGetEvent(IMFAsyncResult* r, IMFMediaEvent** e) override {
        SrwGuard g(&_lock); return _queue ? _queue->EndGetEvent(r, e) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP GetEvent(DWORD f, IMFMediaEvent** e) override {
        SrwGuard g(&_lock); return _queue ? _queue->GetEvent(f, e) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP QueueEvent(MediaEventType t, REFGUID ext, HRESULT hr, const PROPVARIANT* v) override {
        SrwGuard g(&_lock); return _queue ? _queue->QueueEventParamVar(t, ext, hr, v) : MF_E_SHUTDOWN;
    }

    // IMFMediaStream
    STDMETHODIMP GetMediaSource(IMFMediaSource** ppSrc) override {
        if (!ppSrc) return E_POINTER;
        SrwGuard g(&_lock);
        if (!_source) return MF_E_SHUTDOWN;
        *ppSrc = _source;
        _source->AddRef();
        return S_OK;
    }
    STDMETHODIMP GetStreamDescriptor(IMFStreamDescriptor** ppDesc) override {
        if (!ppDesc) return E_POINTER;
        SrwGuard g(&_lock);
        if (!_descriptor) return MF_E_SHUTDOWN;
        *ppDesc = _descriptor;
        _descriptor->AddRef();
        return S_OK;
    }

    STDMETHODIMP RequestSample(IUnknown* pToken) override {
        SrwGuard g(&_lock);
        if (!_queue) return MF_E_SHUTDOWN;

        uint32_t inW = 0, inH = 0;
        bool hasFrame = _receiver && _receiver->CopyLatest(inW, inH, _frameScratch);

        IMFSample* sample = nullptr;
        HRESULT hr = S_OK;
        if (_allocator) {
            hr = _allocator->AllocateSample(&sample);
        } else {
            hr = MFCreateSample(&sample);
            if (SUCCEEDED(hr)) {
                IMFMediaBuffer* b = nullptr;
                hr = MFCreateMemoryBuffer(_width * _height * 3 / 2, &b);
                if (SUCCEEDED(hr)) { sample->AddBuffer(b); b->Release(); }
            }
        }
        if (FAILED(hr) || !sample) {
            SafeRelease(sample);
            return hr;
        }

        IMFMediaBuffer* buf = nullptr;
        hr = sample->GetBufferByIndex(0, &buf);
        if (SUCCEEDED(hr) && buf) {
            IMF2DBuffer* buf2d = nullptr;
            if (SUCCEEDED(buf->QueryInterface(IID_PPV_ARGS(&buf2d))) && buf2d) {
                BYTE* scan0 = nullptr;
                LONG pitch = 0;
                if (SUCCEEDED(buf2d->Lock2D(&scan0, &pitch)) && scan0) {
                    WriteNv12Frame(
                        scan0,
                        scan0 + (size_t)pitch * _height,
                        pitch,
                        _width,
                        _height,
                        hasFrame ? _frameScratch.data() : nullptr,
                        inW,
                        inH
                    );
                    buf2d->Unlock2D();
                }
                buf2d->Release();
            } else {
                BYTE* ptr = nullptr;
                DWORD maxLen = 0, curLen = 0;
                if (SUCCEEDED(buf->Lock(&ptr, &maxLen, &curLen)) && ptr) {
                    DWORD need = _width * _height * 3 / 2;
                    if (maxLen >= need) {
                        WriteNv12Frame(
                            ptr,
                            ptr + (size_t)_width * _height,
                            (LONG)_width,
                            _width,
                            _height,
                            hasFrame ? _frameScratch.data() : nullptr,
                            inW,
                            inH
                        );
                        buf->SetCurrentLength(need);
                    }
                    buf->Unlock();
                }
            }
            buf->Release();
        }

        sample->SetSampleTime(MFGetSystemTime());
        sample->SetSampleDuration(333333);
        if (pToken) {
            sample->SetUnknown(MFSampleExtension_Token, pToken);
        }
        hr = _queue->QueueEventParamUnk(MEMediaSample, GUID_NULL, S_OK, sample);
        sample->Release();
        return hr;
    }

    // IMFMediaStream2
    STDMETHODIMP SetStreamState(MF_STREAM_STATE value) override {
        if (_state == value) return S_OK;
        switch (value) {
        case MF_STREAM_STATE_PAUSED:
            if (_state != MF_STREAM_STATE_RUNNING) return MF_E_INVALID_STATE_TRANSITION;
            _state = value;
            return S_OK;
        case MF_STREAM_STATE_RUNNING:
            return Start(nullptr);
        case MF_STREAM_STATE_STOPPED:
            return Stop();
        default:
            return MF_E_INVALID_STATE_TRANSITION;
        }
    }
    STDMETHODIMP GetStreamState(MF_STREAM_STATE* value) override {
        if (!value) return E_POINTER;
        *value = _state;
        return S_OK;
    }

    // IKsControl
    STDMETHODIMP_(NTSTATUS) KsProperty(PKSPROPERTY, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP_(NTSTATUS) KsMethod(PKSMETHOD, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP_(NTSTATUS) KsEvent(PKSEVENT, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }

private:
    std::atomic<ULONG> _refs{ 1 };
    SRWLOCK _lock;
    IMFMediaSource* _source = nullptr;
    IMFAttributes* _attrs = nullptr;
    IMFMediaEventQueue* _queue = nullptr;
    IMFStreamDescriptor* _descriptor = nullptr;
    IMFVideoSampleAllocatorEx* _allocator = nullptr;
    PipeReceiver* _receiver = nullptr;
    MF_STREAM_STATE _state = MF_STREAM_STATE_STOPPED;
    UINT32 _width = 1920;
    UINT32 _height = 1080;
    std::vector<uint8_t> _frameScratch;
};

class AwcMediaSource : public IMFMediaSource2,
                       public IMFAttributes,
                       public IMFGetService,
                       public IMFSampleAllocatorControl,
                       public IKsControl {
public:
    AwcMediaSource() { InitializeSRWLock(&_lock); ModuleAddRef(); }
    ~AwcMediaSource() { ShutdownInternal(); ModuleRelease(); }

    HRESULT Initialize(IMFAttributes* attrs) {
        HRESULT hr = MFCreateAttributes(&_attrs, 8);
        if (FAILED(hr)) return hr;
        if (attrs) attrs->CopyAllItems(_attrs);

        // Register sensor profile so Windows 11 Camera / Teams / UWP recognize 30fps modes.
        IMFSensorProfileCollection* col = nullptr;
        if (SUCCEEDED(MFCreateSensorProfileCollection(&col)) && col) {
            IMFSensorProfile* prof = nullptr;
            if (SUCCEEDED(MFCreateSensorProfile(KSCAMERAPROFILE_Legacy, 0, nullptr, &prof)) && prof) {
                prof->AddProfileFilter(0, L"((RES==;FRT<=30,1;SUT==))");
                col->AddProfile(prof);
                prof->Release();
            }
            _attrs->SetUnknown(MF_DEVICEMFT_SENSORPROFILE_COLLECTION, col);
            col->Release();
        }

        _stream = new AwcMediaStream();
        hr = _stream->Initialize(this, 0, &_receiver);
        if (FAILED(hr)) { SafeRelease(_stream); return hr; }

        IMFStreamDescriptor* desc = nullptr;
        hr = _stream->GetStreamDescriptor(&desc);
        if (FAILED(hr)) return hr;
        hr = MFCreatePresentationDescriptor(1, &desc, &_pd);
        desc->Release();
        if (FAILED(hr)) return hr;

        hr = MFCreateEventQueue(&_queue);
        if (FAILED(hr)) return hr;

        _receiver.Start();
        return S_OK;
    }

    void ShutdownInternal() {
        if (_consumerActive.exchange(false, std::memory_order_acq_rel)) {
            SignalConsumerActive(false);
        }
        _receiver.Stop();
        SrwGuard g(&_lock);
        if (_queue) { _queue->Shutdown(); SafeRelease(_queue); }
        if (_stream) { _stream->ShutdownInternal(); SafeRelease(_stream); }
        SafeRelease(_pd);
        SafeRelease(_attrs);
    }

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IMFMediaEventGenerator || riid == IID_IMFMediaSource ||
            riid == IID_IMFMediaSourceEx || riid == IID_IMFMediaSource2) {
            *ppv = static_cast<IMFMediaSource2*>(this);
        } else if (riid == IID_IMFAttributes) {
            *ppv = static_cast<IMFAttributes*>(this);
        } else if (riid == IID_IMFGetService) {
            *ppv = static_cast<IMFGetService*>(this);
        } else if (riid == IID_IMFSampleAllocatorControl) {
            *ppv = static_cast<IMFSampleAllocatorControl*>(this);
        } else if (riid == __uuidof(IKsControl)) {
            *ppv = static_cast<IKsControl*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return _refs.fetch_add(1) + 1; }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG r = _refs.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return r;
    }

    FORWARD_ATTRIBUTES(_attrs)

    // IMFMediaEventGenerator
    STDMETHODIMP BeginGetEvent(IMFAsyncCallback* cb, IUnknown* st) override {
        SrwGuard g(&_lock); return _queue ? _queue->BeginGetEvent(cb, st) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP EndGetEvent(IMFAsyncResult* r, IMFMediaEvent** e) override {
        SrwGuard g(&_lock); return _queue ? _queue->EndGetEvent(r, e) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP GetEvent(DWORD f, IMFMediaEvent** e) override {
        SrwGuard g(&_lock); return _queue ? _queue->GetEvent(f, e) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP QueueEvent(MediaEventType t, REFGUID ext, HRESULT hr, const PROPVARIANT* v) override {
        SrwGuard g(&_lock); return _queue ? _queue->QueueEventParamVar(t, ext, hr, v) : MF_E_SHUTDOWN;
    }

    // IMFMediaSource
    STDMETHODIMP CreatePresentationDescriptor(IMFPresentationDescriptor** ppPd) override {
        if (!ppPd) return E_POINTER;
        SrwGuard g(&_lock);
        return _pd ? _pd->Clone(ppPd) : MF_E_SHUTDOWN;
    }
    STDMETHODIMP GetCharacteristics(DWORD* pdw) override {
        if (!pdw) return E_POINTER;
        *pdw = MFMEDIASOURCE_IS_LIVE;
        return S_OK;
    }
    STDMETHODIMP Pause() override { return MF_E_INVALID_STATE_TRANSITION; }
    STDMETHODIMP Shutdown() override { ShutdownInternal(); return S_OK; }

    STDMETHODIMP Start(IMFPresentationDescriptor* pPd, const GUID* pTimeFmt, const PROPVARIANT* pStart) override {
        if (!pPd || !pStart) return E_POINTER;
        if (pTimeFmt && *pTimeFmt != GUID_NULL) return E_INVALIDARG;
        SrwGuard g(&_lock);
        if (!_queue || !_pd || !_stream) return MF_E_SHUTDOWN;

        DWORD count = 0;
        HRESULT hr = pPd->GetStreamDescriptorCount(&count);
        if (FAILED(hr) || count < 1) return E_INVALIDARG;

        BOOL selected = FALSE;
        IMFStreamDescriptor* sd = nullptr;
        hr = pPd->GetStreamDescriptorByIndex(0, &selected, &sd);
        if (FAILED(hr)) return hr;

        IMFMediaType* chosenType = nullptr;
        IMFMediaTypeHandler* handler = nullptr;
        if (SUCCEEDED(sd->GetMediaTypeHandler(&handler)) && handler) {
            handler->GetCurrentMediaType(&chosenType);
            handler->Release();
        }
        sd->Release();

        if (selected) {
            _pd->SelectStream(0);
            _queue->QueueEventParamUnk(MENewStream, GUID_NULL, S_OK, static_cast<IMFMediaStream*>(_stream));
            hr = _stream->Start(chosenType);
            if (FAILED(hr)) { SafeRelease(chosenType); return hr; }
            if (!_consumerActive.exchange(true, std::memory_order_acq_rel)) {
                SignalConsumerActive(true);
            }
        } else {
            _pd->DeselectStream(0);
            _stream->Stop();
            if (_consumerActive.exchange(false, std::memory_order_acq_rel)) {
                SignalConsumerActive(false);
            }
        }
        SafeRelease(chosenType);

        PROPVARIANT var;
        PropVariantInit(&var);
        var.vt = VT_I8;
        var.hVal.QuadPart = MFGetSystemTime();
        hr = _queue->QueueEventParamVar(MESourceStarted, GUID_NULL, S_OK, &var);
        PropVariantClear(&var);
        return hr;
    }

    STDMETHODIMP Stop() override {
        if (_consumerActive.exchange(false, std::memory_order_acq_rel)) {
            SignalConsumerActive(false);
        }
        SrwGuard g(&_lock);
        if (!_queue || !_pd || !_stream) return MF_E_SHUTDOWN;
        _stream->Stop();
        _pd->DeselectStream(0);
        PROPVARIANT var;
        PropVariantInit(&var);
        var.vt = VT_I8;
        var.hVal.QuadPart = MFGetSystemTime();
        HRESULT hr = _queue->QueueEventParamVar(MESourceStopped, GUID_NULL, S_OK, &var);
        PropVariantClear(&var);
        return hr;
    }

    // IMFMediaSourceEx
    STDMETHODIMP GetSourceAttributes(IMFAttributes** ppAttrs) override {
        if (!ppAttrs) return E_POINTER;
        return QueryInterface(IID_PPV_ARGS(ppAttrs));
    }
    STDMETHODIMP GetStreamAttributes(DWORD id, IMFAttributes** ppAttrs) override {
        if (!ppAttrs) return E_POINTER;
        SrwGuard g(&_lock);
        if (id != 0 || !_stream) return E_FAIL;
        return _stream->QueryInterface(IID_PPV_ARGS(ppAttrs));
    }
    STDMETHODIMP SetD3DManager(IUnknown*) override {
        // Keep system-memory allocator so Lock2D/Lock works universally across UWP & Win32 apps.
        return S_OK;
    }

    // IMFMediaSource2
    STDMETHODIMP SetMediaType(DWORD, IMFMediaType*) override { return S_OK; }

    // IMFGetService
    STDMETHODIMP GetService(REFGUID, REFIID, LPVOID*) override { return MF_E_UNSUPPORTED_SERVICE; }

    // IMFSampleAllocatorControl
    STDMETHODIMP SetDefaultAllocator(DWORD streamId, IUnknown* pAlloc) override {
        SrwGuard g(&_lock);
        if (streamId != 0 || !_stream) return E_FAIL;
        return _stream->SetAllocator(pAlloc);
    }
    STDMETHODIMP GetAllocatorUsage(DWORD streamId, DWORD* pInStreamId, MFSampleAllocatorUsage* peUsage) override {
        if (!pInStreamId || !peUsage || streamId != 0) return E_INVALIDARG;
        *pInStreamId = 0;
        *peUsage = MFSampleAllocatorUsage_UsesProvidedAllocator;
        return S_OK;
    }

    // IKsControl
    STDMETHODIMP_(NTSTATUS) KsProperty(PKSPROPERTY, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP_(NTSTATUS) KsMethod(PKSMETHOD, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP_(NTSTATUS) KsEvent(PKSEVENT, ULONG, LPVOID, ULONG, ULONG* ret) override {
        if (ret) *ret = 0;
        return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }

private:
    std::atomic<ULONG> _refs{ 1 };
    SRWLOCK _lock;
    IMFAttributes* _attrs = nullptr;
    IMFMediaEventQueue* _queue = nullptr;
    IMFPresentationDescriptor* _pd = nullptr;
    AwcMediaStream* _stream = nullptr;
    PipeReceiver _receiver;
    std::atomic<bool> _consumerActive{ false };
};

class AwcActivator : public IMFActivate {
public:
    AwcActivator() { ModuleAddRef(); }
    ~AwcActivator() {
        SafeRelease(_source);
        SafeRelease(_attrs);
        ModuleRelease();
    }

    HRESULT Initialize() {
        HRESULT hr = MFCreateAttributes(&_attrs, 8);
        if (FAILED(hr)) return hr;
        _attrs->SetUINT32(MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 1);
        _attrs->SetGUID(MFT_TRANSFORM_CLSID_Attribute, CLSID_AwcVCam);
        _source = new AwcMediaSource();
        return _source->Initialize(_attrs);
    }

    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IMFAttributes || riid == IID_IMFActivate) {
            *ppv = static_cast<IMFActivate*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return _refs.fetch_add(1) + 1; }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG r = _refs.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return r;
    }

    FORWARD_ATTRIBUTES(_attrs)

    STDMETHODIMP ActivateObject(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (!_source) return MF_E_SHUTDOWN;
        return _source->QueryInterface(riid, ppv);
    }
    STDMETHODIMP ShutdownObject() override {
        return S_OK;
    }
    STDMETHODIMP DetachObject() override {
        SafeRelease(_source);
        return S_OK;
    }

private:
    std::atomic<ULONG> _refs{ 1 };
    IMFAttributes* _attrs = nullptr;
    AwcMediaSource* _source = nullptr;
};

class AwcClassFactory : public IClassFactory {
public:
    AwcClassFactory() { ModuleAddRef(); }
    ~AwcClassFactory() { ModuleRelease(); }

    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == IID_IUnknown || riid == IID_IClassFactory) {
            *ppv = static_cast<IClassFactory*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return _refs.fetch_add(1) + 1; }
    STDMETHODIMP_(ULONG) Release() override {
        ULONG r = _refs.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return r;
    }

    STDMETHODIMP CreateInstance(IUnknown* outer, REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (outer) return CLASS_E_NOAGGREGATION;
        auto* act = new AwcActivator();
        HRESULT hr = act->Initialize();
        if (SUCCEEDED(hr)) hr = act->QueryInterface(riid, ppv);
        act->Release();
        return hr;
    }
    STDMETHODIMP LockServer(BOOL lock) override {
        if (lock) ModuleAddRef();
        else ModuleRelease();
        return S_OK;
    }

private:
    std::atomic<ULONG> _refs{ 1 };
};

BOOL APIENTRY DllMain(HMODULE hModule, DWORD reason, LPVOID) {
    if (reason == DLL_PROCESS_ATTACH) {
        g_hModule = hModule;
        DisableThreadLibraryCalls(hModule);
    }
    return TRUE;
}

STDAPI DllCanUnloadNow() {
    return g_moduleLock.load(std::memory_order_relaxed) == 0 ? S_OK : S_FALSE;
}

STDAPI DllGetClassObject(REFCLSID rclsid, REFIID riid, LPVOID* ppv) {
    if (!ppv) return E_POINTER;
    *ppv = nullptr;
    if (rclsid != CLSID_AwcVCam) return CLASS_E_CLASSNOTAVAILABLE;
    auto* f = new AwcClassFactory();
    HRESULT hr = f->QueryInterface(riid, ppv);
    f->Release();
    return hr;
}

STDAPI DllRegisterServer() {
    wchar_t path[MAX_PATH]{};
    DWORD n = GetModuleFileNameW(g_hModule, path, MAX_PATH);
    if (n == 0 || n >= MAX_PATH) return HRESULT_FROM_WIN32(GetLastError());

    wchar_t keyPath[256]{};
    swprintf_s(keyPath, L"Software\\Classes\\CLSID\\%s\\InprocServer32", AWC_VCAM_CLSID_STR);
    HRESULT hr = WriteRegStr(HKEY_LOCAL_MACHINE, keyPath, nullptr, path);
    if (FAILED(hr)) return hr;
    return WriteRegStr(HKEY_LOCAL_MACHINE, keyPath, L"ThreadingModel", L"Both");
}

STDAPI DllUnregisterServer() {
    wchar_t keyPath[256]{};
    swprintf_s(keyPath, L"Software\\Classes\\CLSID\\%s", AWC_VCAM_CLSID_STR);
    LONG rc = RegDeleteTreeW(HKEY_LOCAL_MACHINE, keyPath);
    return (rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND) ? S_OK : HRESULT_FROM_WIN32(rc);
}
