#pragma once

#include <windows.h>
#include <cstdint>

// {7A8E2B41-9D3C-4E5F-B2A1-6C4D8E0F1A23}
static const GUID CLSID_AwcVCam = {
    0x7a8e2b41, 0x9d3c, 0x4e5f, { 0xb2, 0xa1, 0x6c, 0x4d, 0x8e, 0x0f, 0x1a, 0x23 }
};

static const wchar_t* AWC_VCAM_CLSID_STR = L"{7A8E2B41-9D3C-4E5F-B2A1-6C4D8E0F1A23}";
static const wchar_t* AWC_VCAM_PIPE_NAME = L"\\\\.\\pipe\\AWC_MF_VCam_v1";
static const wchar_t* AWC_VCAM_CTRL_PIPE_NAME = L"\\\\.\\pipe\\AWC_MF_VCam_Ctrl_v1";

#pragma pack(push, 1)
struct AwcFrameHeader {
    char magic[4];       // "AWCF"
    uint32_t version;    // 1
    uint32_t width;      // even, e.g. 1280 / 1920 / 3840
    uint32_t height;     // even, e.g. 720 / 1080 / 2160
    uint64_t pts_100ns;  // MF 100ns timestamp
};
#pragma pack(pop)

static_assert(sizeof(AwcFrameHeader) == 24, "AwcFrameHeader must be 24 bytes");
static const uint32_t AWC_MAX_DIM = 4096;
static const uint32_t AWC_MAX_NV12_BYTES = (3840u * 2160u * 3u) / 2u + (4096u * 64u);
