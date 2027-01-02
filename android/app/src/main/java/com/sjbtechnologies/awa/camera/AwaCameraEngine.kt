package com.sjbtechnologies.awa.camera

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.MeteringRectangle
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import com.sjbtechnologies.awa.stream.RawStreamServer
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Direct zero-copy Camera2 -> MediaCodec.createInputSurface() hardware encoder engine.
 *
 * No OpenGlView, no EGL shader pass, no RTSP/RTP overhead, and no display dependency:
 * - Streaming survives screen-off and backgrounding cleanly (optional preview Surface
 *   attaches/detaches dynamically via session reconfiguration without stopping MediaCodec).
 * - Low-latency encoder configuration (KEY_LOW_LATENCY, KEY_LATENCY=0, KEY_PRIORITY=0,
 *   KEY_OPERATING_RATE, KEY_MAX_B_FRAMES=0, 1s GOP, CBR, H.264 High / HEVC Main).
 * - Rotation is transmitted as 1-byte frame metadata instead of burning mobile GPU cycles.
 * - Unlocks 2K (2560x1440) and 4K (3840x2160) on BOTH front and rear cameras when sensor
 *   resolution supports them (Samsung hides front 4K/2K from JPEG/default Camera2 lists).
 */
class AwaCameraEngine(
    private val context: Context,
    private val rawServer: RawStreamServer,
    private val onStateChanged: (running: Boolean, width: Int, height: Int, encoderName: String, profileLabel: String) -> Unit = { _, _, _, _, _ -> },
    private val onTelemetry: (actualFps: Float, actualBitrateBps: Long) -> Unit = { _, _ -> },
    private val onPreviewActive: (active: Boolean) -> Unit = {},
    private val onFatalError: (reason: String) -> Unit = {}
) {
    data class CameraCaps(
        val cameraId: String,
        val sensorOrientation: Int,
        val isFront: Boolean,
        val hasFlash: Boolean,
        val exposureRange: IntRange,
        val zoomRange: ClosedFloatingPointRange<Float>,
        val maxFocusDistance: Float,
        val hasManualFocus: Boolean,
        val supportedSizes: List<Size>,
        val supportedFps: List<Int>,
        val fpsRanges: List<Range<Int>>,
        val noiseReductionMode: Int? = null,
        val edgeMode: Int? = null,
        val aberrationMode: Int? = null,
        val hotPixelMode: Int? = null,
        val shadingMode: Int? = null,
        val antibandingMode: Int? = null
    )

    data class EngineConfig(
        val isFront: Boolean = false,
        val width: Int = 1280,
        val height: Int = 720,
        val fps: Int = 30,
        val isHevc: Boolean = false,
        val bitrateKbpsOverride: Int? = null,
        val zoom: Float = 1.0f,
        val exposureIndex: Int = 0,
        val autofocus: Boolean = true,
        val focusDistance: Float = 0f,
        val flashEnabled: Boolean = false,
        val rotationCode: Byte = 0
    )

    private val cameraManager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
    private val stateLock = Any()

    private var cameraThread: HandlerThread? = null
    private var cameraHandler: Handler? = null

    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var previewRequestBuilder: CaptureRequest.Builder? = null
    private var encoder: MediaCodec? = null
    private var encoderSurface: Surface? = null
    private var drainThread: Thread? = null

    @Volatile private var previewSurface: Surface? = null
    @Volatile private var activeConfig: EngineConfig = EngineConfig()
    @Volatile private var activeCaps: CameraCaps? = null
    @Volatile private var running = false
    @Volatile private var draining = false
    @Volatile private var lastSentRotation: Byte = -1
    @Volatile private var encoderName: String = ""
    @Volatile private var profileLabel: String = ""
    @Volatile private var activeBitrateBps: Int = 0

    private val sessionGeneration = AtomicInteger(0)
    private val syncFrameRequested = AtomicBoolean(false)
    private val totalEncodedFrames = AtomicLong(0)
    private var statsWindowStartNs = 0L
    private var statsFrames = 0
    private var statsBytes = 0L
    private var statsLagSumMs = 0.0
    private var statsLagCount = 0
    private var lastEncLogNs = 0L

    val isRunning: Boolean
        get() = running

    val currentCaps: CameraCaps?
        get() = activeCaps

    val currentEncoderName: String
        get() = encoderName

    val currentProfileLabel: String
        get() = profileLabel

    val currentBitrateBps: Int
        get() = activeBitrateBps

    fun queryCaps(isFront: Boolean): CameraCaps {
        val targetFacing = if (isFront) {
            CameraCharacteristics.LENS_FACING_FRONT
        } else {
            CameraCharacteristics.LENS_FACING_BACK
        }
        val camId = cameraManager.cameraIdList.firstOrNull { id ->
            cameraManager.getCameraCharacteristics(id)
                .get(CameraCharacteristics.LENS_FACING) == targetFacing
        } ?: cameraManager.cameraIdList.first()

        val chars = cameraManager.getCameraCharacteristics(camId)
        val sensorOrientation = chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
        val hasFlash = chars.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) ?: false
        val aeRange = chars.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE)
        val exposureRange = if (aeRange != null) aeRange.lower..aeRange.upper else 0..0

        val zoomRange = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            chars.get(CameraCharacteristics.CONTROL_ZOOM_RATIO_RANGE)?.let {
                it.lower..it.upper.coerceAtMost(8.0f)
            } ?: 1.0f..(chars.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM) ?: 1.0f).coerceAtMost(8.0f)
        } else {
            1.0f..(chars.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM) ?: 1.0f).coerceAtMost(8.0f)
        }

        val minFocus = chars.get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE) ?: 0f
        val hasManualFocus = minFocus > 0f

        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val mediaCodecSizes = map?.getOutputSizes(MediaCodec::class.java)?.toList().orEmpty()
        val surfaceTexSizes = map?.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
        val jpegSizes = map?.getOutputSizes(ImageFormat.JPEG)?.toList().orEmpty()
        val advertised = (mediaCodecSizes + surfaceTexSizes + jpegSizes).toSet()

        val pixelArray = chars.get(CameraCharacteristics.SENSOR_INFO_PIXEL_ARRAY_SIZE)
        val sensorW = pixelArray?.width ?: 0
        val sensorH = pixelArray?.height ?: 0
        val sensorMaxDim = maxOf(sensorW, sensorH)
        val sensorMinDim = minOf(sensorW, sensorH)

        // Standard webcam ladder. Samsung exposes front 2K/4K via vendor stream tables
        // while omitting them from JPEG/default lists; include them whenever the physical
        // sensor array fits them (actual encode is verified and falls back cleanly if rejected).
        val candidates = listOf(
            Size(640, 480),
            Size(1280, 720),
            Size(1920, 1080),
            Size(2560, 1440),
            Size(3840, 2160)
        )
        val supported = candidates.filter { s ->
            val inAdvertised = advertised.any { it.width == s.width && it.height == s.height }
            val fitsSensor = sensorMaxDim >= s.width && sensorMinDim >= s.height
            inAdvertised || fitsSensor || s.width <= 1280
        }

        val fpsRanges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)?.toList().orEmpty()
        val fpsList = mutableListOf(15, 30)
        if (fpsRanges.any { it.upper >= 60 }) {
            fpsList.add(60)
        }

        fun pickMode(key: CameraCharacteristics.Key<IntArray>, vararg preferred: Int): Int? {
            val avail = chars.get(key) ?: return null
            return preferred.firstOrNull { avail.contains(it) }
        }

        // Highest-quality Spectra ISP modes available on this sensor (zero CPU cost)
        // plus AUTO/50Hz antibanding to eliminate indoor LED/fluorescent flicker bars.
        val nrMode = pickMode(
            CameraCharacteristics.NOISE_REDUCTION_AVAILABLE_NOISE_REDUCTION_MODES,
            CameraMetadata.NOISE_REDUCTION_MODE_HIGH_QUALITY,
            CameraMetadata.NOISE_REDUCTION_MODE_FAST
        )
        val edgeMode = pickMode(
            CameraCharacteristics.EDGE_AVAILABLE_EDGE_MODES,
            CameraMetadata.EDGE_MODE_HIGH_QUALITY,
            CameraMetadata.EDGE_MODE_FAST
        )
        val abMode = pickMode(
            CameraCharacteristics.COLOR_CORRECTION_AVAILABLE_ABERRATION_MODES,
            CameraMetadata.COLOR_CORRECTION_ABERRATION_MODE_HIGH_QUALITY,
            CameraMetadata.COLOR_CORRECTION_ABERRATION_MODE_FAST
        )
        val hpMode = pickMode(
            CameraCharacteristics.HOT_PIXEL_AVAILABLE_HOT_PIXEL_MODES,
            CameraMetadata.HOT_PIXEL_MODE_HIGH_QUALITY,
            CameraMetadata.HOT_PIXEL_MODE_FAST
        )
        val shMode = pickMode(
            CameraCharacteristics.SHADING_AVAILABLE_MODES,
            CameraMetadata.SHADING_MODE_HIGH_QUALITY,
            CameraMetadata.SHADING_MODE_FAST
        )
        val antibandMode = pickMode(
            CameraCharacteristics.CONTROL_AE_AVAILABLE_ANTIBANDING_MODES,
            CameraMetadata.CONTROL_AE_ANTIBANDING_MODE_AUTO,
            CameraMetadata.CONTROL_AE_ANTIBANDING_MODE_50HZ,
            CameraMetadata.CONTROL_AE_ANTIBANDING_MODE_60HZ
        )

        return CameraCaps(
            cameraId = camId,
            sensorOrientation = sensorOrientation,
            isFront = isFront,
            hasFlash = hasFlash,
            exposureRange = exposureRange,
            zoomRange = zoomRange,
            maxFocusDistance = minFocus,
            hasManualFocus = hasManualFocus,
            supportedSizes = supported.ifEmpty { listOf(Size(1280, 720)) },
            supportedFps = fpsList,
            fpsRanges = fpsRanges,
            noiseReductionMode = nrMode,
            edgeMode = edgeMode,
            aberrationMode = abMode,
            hotPixelMode = hpMode,
            shadingMode = shMode,
            antibandingMode = antibandMode
        )
    }

    fun start(config: EngineConfig) {
        synchronized(stateLock) {
            stopLocked()
            activeConfig = config
            val caps = queryCaps(config.isFront)
            activeCaps = caps
            lastSentRotation = config.rotationCode
            running = true
            val gen = sessionGeneration.incrementAndGet()

            ensureCameraThread()
            cameraHandler?.post {
                startInternal(config, caps, gen)
            }
        }
    }

    fun stop() {
        synchronized(stateLock) {
            stopLocked()
        }
    }

    private fun releaseEncoderResources(gen: Int) {
        val dt: Thread?
        val enc: MediaCodec?
        val surf: Surface?
        synchronized(stateLock) {
            if (sessionGeneration.get() != gen) return
            draining = false
            dt = drainThread
            drainThread = null
            enc = encoder
            encoder = null
            surf = encoderSurface
            encoderSurface = null
            encoderName = ""
            profileLabel = ""
            activeBitrateBps = 0
        }
        try {
            dt?.interrupt()
            dt?.join(500)
        } catch (_: Exception) {
        }
        try {
            enc?.stop()
        } catch (_: Exception) {
        }
        try {
            enc?.release()
        } catch (_: Exception) {
        }
        try {
            surf?.release()
        } catch (_: Exception) {
        }
    }

    private fun stopLocked() {
        running = false
        draining = false
        sessionGeneration.incrementAndGet()
        rawServer.disconnectAllClients()
        rawServer.clearConfig()

        try {
            captureSession?.stopRepeating()
        } catch (_: Exception) {
        }
        try {
            captureSession?.close()
        } catch (_: Exception) {
        }
        captureSession = null

        try {
            cameraDevice?.close()
        } catch (_: Exception) {
        }
        cameraDevice = null
        previewRequestBuilder = null

        try {
            drainThread?.interrupt()
            drainThread?.join(500)
        } catch (_: Exception) {
        }
        drainThread = null

        try {
            encoder?.stop()
        } catch (_: Exception) {
        }
        try {
            encoder?.release()
        } catch (_: Exception) {
        }
        encoder = null

        try {
            encoderSurface?.release()
        } catch (_: Exception) {
        }
        encoderSurface = null

        encoderName = ""
        profileLabel = ""
        activeBitrateBps = 0

        try {
            cameraThread?.quitSafely()
        } catch (_: Exception) {
        }
        cameraThread = null
        cameraHandler = null

        onStateChanged(false, activeConfig.width, activeConfig.height, "", "")
        onPreviewActive(false)
    }

    fun attachPreviewSurface(surface: Surface?) {
        val prev = previewSurface
        if (prev === surface) return
        previewSurface = surface
        val h = cameraHandler
        if (running && h != null && cameraDevice != null && encoderSurface != null) {
            val gen = sessionGeneration.get()
            h.post {
                if (running && sessionGeneration.get() == gen) {
                    recreateCaptureSession(gen)
                }
            }
        }
    }

    fun updateRotation(rotationCode: Byte) {
        activeConfig = activeConfig.copy(rotationCode = rotationCode)
        rawServer.updateRotation(rotationCode)
    }

    fun requestSyncFrame() {
        syncFrameRequested.set(true)
        try {
            val b = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            }
            encoder?.setParameters(b)
        } catch (e: Exception) {
            Log.d("AWA-ENC", "requestSyncFrame failed: ${e.message}")
        }
    }

    fun updateZoom(zoom: Float) {
        val caps = activeCaps ?: return
        val clamped = zoom.coerceIn(caps.zoomRange.start, caps.zoomRange.endInclusive)
        activeConfig = activeConfig.copy(zoom = clamped)
        applyRepeatingParams()
    }

    fun updateExposure(index: Int) {
        val caps = activeCaps ?: return
        val clamped = if (caps.exposureRange.first <= caps.exposureRange.last) {
            index.coerceIn(caps.exposureRange.first, caps.exposureRange.last)
        } else index
        activeConfig = activeConfig.copy(exposureIndex = clamped)
        applyRepeatingParams()
    }

    fun updateFlash(enabled: Boolean) {
        activeConfig = activeConfig.copy(flashEnabled = enabled)
        applyRepeatingParams()
    }

    fun updateFocus(autofocus: Boolean, focusDistanceNormalized: Float) {
        val clamped = focusDistanceNormalized.coerceIn(0f, 1f)
        activeConfig = activeConfig.copy(autofocus = autofocus, focusDistance = clamped)
        applyRepeatingParams()
    }

    fun tapToFocus(normX: Float, normY: Float) {
        val h = cameraHandler ?: return
        val caps = activeCaps ?: return
        h.post {
            val session = captureSession ?: return@post
            val builder = previewRequestBuilder ?: return@post
            val device = cameraDevice ?: return@post
            try {
                val chars = cameraManager.getCameraCharacteristics(caps.cameraId)
                val rect = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE) ?: return@post
                val cx = (normX.coerceIn(0.05f, 0.95f) * rect.width()).toInt()
                val cy = (normY.coerceIn(0.05f, 0.95f) * rect.height()).toInt()
                val half = minOf(rect.width(), rect.height()) / 12
                val region = Rect(
                    (cx - half).coerceAtLeast(0),
                    (cy - half).coerceAtLeast(0),
                    (cx + half).coerceAtMost(rect.width()),
                    (cy + half).coerceAtMost(rect.height())
                )
                val mr = arrayOf(MeteringRectangle(region, MeteringRectangle.METERING_WEIGHT_MAX))
                builder.set(CaptureRequest.CONTROL_AF_REGIONS, mr)
                builder.set(CaptureRequest.CONTROL_AE_REGIONS, mr)
                builder.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_AUTO)
                builder.set(CaptureRequest.CONTROL_AF_TRIGGER, CaptureRequest.CONTROL_AF_TRIGGER_START)
                session.capture(builder.build(), null, h)
                builder.set(CaptureRequest.CONTROL_AF_TRIGGER, CaptureRequest.CONTROL_AF_TRIGGER_IDLE)
                session.setRepeatingRequest(builder.build(), null, h)
                activeConfig = activeConfig.copy(autofocus = true)
            } catch (e: Exception) {
                Log.w("AWA-CAM", "tapToFocus failed on ${device.id}: ${e.message}")
            }
        }
    }

    private fun ensureCameraThread() {
        if (cameraThread != null) return
        cameraThread = HandlerThread("AWA-Camera").also {
            it.start()
            cameraHandler = Handler(it.looper)
        }
    }

    private fun defaultBitrateBps(width: Int, height: Int, fps: Int, isHevc: Boolean): Int {
        // Generous streaming ceilings so shadows, hair, and motion stay crisp with
        // far less compression than typical MJPEG webcams.
        val base30 = when {
            width >= 3840 || height >= 2160 -> if (isHevc) 28_000_000 else 45_000_000
            width >= 2560 || height >= 1440 -> if (isHevc) 14_000_000 else 24_000_000
            width >= 1920 || height >= 1080 -> if (isHevc) 8_000_000 else 14_000_000
            width >= 1280 || height >= 720 -> if (isHevc) 5_000_000 else 8_000_000
            else -> if (isHevc) 2_500_000 else 4_000_000
        }
        return when {
            fps <= 18 -> (base30 * 0.55f).toInt()
            fps >= 50 -> (base30 * 1.4f).toInt()
            else -> base30
        }
    }

    private fun pickHardwareEncoder(mime: String): String? {
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
        val candidates = list.codecInfos.filter { info ->
            info.isEncoder && info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
        }
        // Prefer Qualcomm / vendor hardware encoders (zero CPU, dedicated silicon).
        val preferred = candidates.firstOrNull { info ->
            val n = info.name.lowercase()
            n.startsWith("c2.qti.") || n.startsWith("omx.qcom.")
        } ?: candidates.firstOrNull { info ->
            val n = info.name.lowercase()
            !n.startsWith("c2.android.") && !n.startsWith("omx.google.")
        } ?: candidates.firstOrNull()
        return preferred?.name
    }

    private fun configureEncoder(config: EngineConfig): Triple<MediaCodec, Surface, Pair<String, String>> {
        val mime = if (config.isHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val pickedName = pickHardwareEncoder(mime)
        val bitrate = config.bitrateKbpsOverride?.takeIf { it in 500..80_000 }?.times(1000)
            ?: defaultBitrateBps(config.width, config.height, config.fps, config.isHevc)

        data class Attempt(
            val label: String,
            val profile: Int?,
            val level: Int?,
            val useCbr: Boolean,
            val useKeyLowLatency: Boolean,
            val useKeyLatencyZero: Boolean,
            val useQtiLowLatency: Boolean,
            val useBt709Tags: Boolean
        )

        val avcLevel = when {
            config.width >= 3840 || heightAtLeast(config, 2160) -> MediaCodecInfo.CodecProfileLevel.AVCLevel51
            config.width >= 2560 || heightAtLeast(config, 1440) -> MediaCodecInfo.CodecProfileLevel.AVCLevel5
            config.width >= 1920 || heightAtLeast(config, 1080) -> {
                if (config.fps > 30) MediaCodecInfo.CodecProfileLevel.AVCLevel42
                else MediaCodecInfo.CodecProfileLevel.AVCLevel4
            }
            else -> MediaCodecInfo.CodecProfileLevel.AVCLevel31
        }
        val hevcLevel = when {
            config.width >= 3840 || heightAtLeast(config, 2160) -> MediaCodecInfo.CodecProfileLevel.HEVCMainTierLevel51
            else -> MediaCodecInfo.CodecProfileLevel.HEVCMainTierLevel41
        }

        val attempts = if (config.isHevc) {
            listOf(
                // QTI vendor low-latency succeeds directly on Snapdragon OMX encoders;
                // putting it first avoids wasted failed configure() calls on every switch.
                Attempt("HEVC Main QTI-LL-CBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, false, false, true, true),
                Attempt("HEVC Main LL+QTI-CBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, true, true, true, true),
                Attempt("HEVC Main LowLat-CBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, true, false, false, true),
                Attempt("HEVC Main Lat0-CBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, false, true, false, true),
                Attempt("HEVC Main CBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, false, false, false, true),
                Attempt("HEVC Main CBR-NoColor", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, hevcLevel, true, false, false, false, false),
                Attempt("HEVC Main VBR", MediaCodecInfo.CodecProfileLevel.HEVCProfileMain, null, false, true, false, false, false),
                Attempt("HEVC Default", null, null, false, false, false, false, false)
            )
        } else {
            listOf(
                Attempt("H.264 High QTI-LL-CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, false, false, true, true),
                Attempt("H.264 High LL+QTI-CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, true, true, true, true),
                Attempt("H.264 High LowLat-CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, true, false, false, true),
                Attempt("H.264 High Lat0-CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, false, true, false, true),
                Attempt("H.264 High CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, false, false, false, true),
                Attempt("H.264 High CBR-NoColor", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, avcLevel, true, false, false, false, false),
                Attempt("H.264 High VBR", MediaCodecInfo.CodecProfileLevel.AVCProfileHigh, null, false, true, false, false, false),
                Attempt("H.264 Main LowLat-CBR", MediaCodecInfo.CodecProfileLevel.AVCProfileMain, avcLevel, true, true, false, false, false),
                Attempt("H.264 Default", null, null, false, false, false, false, false)
            )
        }

        var lastErr: Exception? = null
        for (a in attempts) {
            val codec = try {
                if (pickedName != null) MediaCodec.createByCodecName(pickedName)
                else MediaCodec.createEncoderByType(mime)
            } catch (e: Exception) {
                lastErr = e
                continue
            }

            try {
                val fmt = MediaFormat.createVideoFormat(mime, config.width, config.height).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bitrate)
                    setInteger(MediaFormat.KEY_FRAME_RATE, config.fps)
                    // 2s GOP halves bitrate-starving IDR spikes while keeping joins instant
                    // (RawStreamServer requests an immediate sync frame on every client connect).
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                    setInteger(MediaFormat.KEY_OPERATING_RATE, config.fps)
                    setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
                    setInteger(
                        MediaFormat.KEY_BITRATE_MODE,
                        if (a.useCbr) MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                        else MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
                    )
                    if (a.useBt709Tags) {
                        // Prevent Samsung/QCOM hybrid bt2020+bt470bg / full-vs-tv mismatch.
                        setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                        setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
                        setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                    }
                    if (a.useKeyLatencyZero && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                        setInteger(MediaFormat.KEY_LATENCY, 0)
                    }
                    if (a.useKeyLowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    }
                    if (a.useQtiLowLatency) {
                        setInteger("vendor.qti-ext-enc-low-latency.enable", 1)
                    }
                    if (a.profile != null) {
                        setInteger(MediaFormat.KEY_PROFILE, a.profile)
                    }
                    if (a.level != null) {
                        setInteger(MediaFormat.KEY_LEVEL, a.level)
                    }
                }
                codec.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                val surf = codec.createInputSurface()
                codec.start()
                activeBitrateBps = bitrate
                val name = codec.name
                Log.i(
                    "AWA-ENC",
                    "Configured $name [${a.label}] ${config.width}x${config.height}@${config.fps} bitrate=${bitrate / 1000}kbps"
                )
                return Triple(codec, surf, name to a.label)
            } catch (e: Exception) {
                lastErr = e
                val detail = if (e is MediaCodec.CodecException) {
                    "${e.javaClass.simpleName}(code=${e.errorCode}, recoverable=${e.isRecoverable}, transient=${e.isTransient}, diag=${e.diagnosticInfo})"
                } else {
                    "${e.javaClass.simpleName}: ${e.message}"
                }
                Log.w("AWA-ENC", "Attempt '${a.label}' failed: $detail")
                try {
                    codec.release()
                } catch (_: Exception) {
                }
            }
        }
        throw IllegalStateException("Failed to configure video encoder for $mime ${config.width}x${config.height}", lastErr)
    }

    private fun heightAtLeast(c: EngineConfig, h: Int): Boolean = c.height >= h

    @SuppressLint("MissingPermission")
    private fun startInternal(config: EngineConfig, caps: CameraCaps, gen: Int) {
        if (!running || sessionGeneration.get() != gen) return

        // Try requested resolution first, then fall back cleanly if sensor/HAL rejects it.
        val fallbackChain = buildList {
            add(Size(config.width, config.height))
            for (sz in listOf(Size(1920, 1080), Size(1280, 720), Size(640, 480))) {
                if (sz.width < config.width) add(sz)
            }
        }

        var chosenSize: Size? = null
        for (sz in fallbackChain) {
            try {
                val cfgAttempt = config.copy(width = sz.width, height = sz.height)
                val (codec, surf, info) = configureEncoder(cfgAttempt)
                encoder = codec
                encoderSurface = surf
                encoderName = info.first
                profileLabel = info.second
                activeConfig = cfgAttempt
                chosenSize = sz
                break
            } catch (e: Exception) {
                Log.e("AWA-ENC", "Encoder failed at ${sz.width}x${sz.height}: ${e.message}")
            }
        }
        if (chosenSize == null || encoder == null || encoderSurface == null) {
            Log.e("AWA-CAM", "No encoder configuration succeeded")
            running = false
            onStateChanged(false, config.width, config.height, "", "")
            return
        }

        val codecByte = if (activeConfig.isHevc) RawStreamServer.CODEC_H265 else RawStreamServer.CODEC_H264
        rawServer.updateStreamInfo(codecByte, chosenSize.width, chosenSize.height, activeConfig.rotationCode)
        startDrainThread(encoder!!, gen)

        try {
            cameraManager.openCamera(caps.cameraId, object : CameraDevice.StateCallback() {
                override fun onOpened(device: CameraDevice) {
                    if (!running || sessionGeneration.get() != gen) {
                        device.close()
                        return
                    }
                    cameraDevice = device
                    Log.i("AWA-CAM", "Opened camera ${device.id} (front=${caps.isFront}) for ${chosenSize.width}x${chosenSize.height}@${activeConfig.fps}")
                    recreateCaptureSession(gen)
                    onStateChanged(true, chosenSize.width, chosenSize.height, encoderName, profileLabel)
                }

                override fun onDisconnected(device: CameraDevice) {
                    Log.w("AWA-CAM", "Camera ${device.id} disconnected")
                    device.close()
                    if (cameraDevice === device) {
                        cameraDevice = null
                    }
                    if (running && sessionGeneration.get() == gen) {
                        rawServer.disconnectAllClients()
                        rawServer.clearConfig()
                        running = false
                        releaseEncoderResources(gen)
                        onStateChanged(false, chosenSize.width, chosenSize.height, "", "")
                        onFatalError("Camera ${device.id} disconnected")
                    }
                }

                override fun onError(device: CameraDevice, error: Int) {
                    Log.e("AWA-CAM", "Camera ${device.id} error=$error")
                    device.close()
                    if (cameraDevice === device) {
                        cameraDevice = null
                    }
                    if (running && sessionGeneration.get() == gen) {
                        rawServer.disconnectAllClients()
                        rawServer.clearConfig()
                        running = false
                        releaseEncoderResources(gen)
                        onStateChanged(false, chosenSize.width, chosenSize.height, "", "")
                        onFatalError("Camera ${device.id} error=$error")
                    }
                }
            }, cameraHandler)
        } catch (e: Exception) {
            Log.e("AWA-CAM", "openCamera failed: ${e.message}", e)
            running = false
            releaseEncoderResources(gen)
            onStateChanged(false, chosenSize.width, chosenSize.height, "", "")
        }
    }

    @Suppress("DEPRECATION")
    private fun recreateCaptureSession(gen: Int) {
        val device = cameraDevice ?: return
        val encSurf = encoderSurface ?: return
        val h = cameraHandler ?: return
        if (!running || sessionGeneration.get() != gen) return

        val prevSurf = previewSurface?.takeIf { it.isValid }
        val surfaces = if (prevSurf != null) listOf(encSurf, prevSurf) else listOf(encSurf)

        try {
            captureSession?.close()
        } catch (_: Exception) {
        }
        captureSession = null

        try {
            device.createCaptureSession(surfaces, object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(session: CameraCaptureSession) {
                    if (!running || sessionGeneration.get() != gen) {
                        session.close()
                        return
                    }
                    captureSession = session
                    try {
                        val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
                        builder.addTarget(encSurf)
                        if (prevSurf != null && prevSurf.isValid) {
                            builder.addTarget(prevSurf)
                        }
                        previewRequestBuilder = builder
                        applyParamsToBuilder(builder)
                        session.setRepeatingRequest(builder.build(), null, h)
                        onPreviewActive(prevSurf != null)
                        Log.i(
                            "AWA-CAM",
                            "CaptureSession active (${surfaces.size} surface(s), preview=${prevSurf != null})"
                        )
                        requestSyncFrame()
                    } catch (e: Exception) {
                        Log.e("AWA-CAM", "setRepeatingRequest failed: ${e.message}", e)
                    }
                }

                override fun onConfigureFailed(session: CameraCaptureSession) {
                    Log.e("AWA-CAM", "CaptureSession configure failed (surfaces=${surfaces.size})")
                    // If preview surface caused rejection (e.g. combo limit at 4K), retry encoder-only!
                    if (prevSurf != null && running && sessionGeneration.get() == gen) {
                        Log.w("AWA-CAM", "Retrying CaptureSession with encoder surface only")
                        previewSurface = null
                        onPreviewActive(false)
                        recreateCaptureSession(gen)
                    }
                }
            }, h)
        } catch (e: Exception) {
            Log.e("AWA-CAM", "createCaptureSession failed: ${e.message}", e)
        }
    }

    private fun pickTargetFpsRange(caps: CameraCaps, targetFps: Int): Range<Int>? {
        val ranges = caps.fpsRanges
        if (ranges.isEmpty()) return null
        // Exact fixed range prevents Camera2 from dropping frame rate in dim lighting.
        ranges.firstOrNull { it.lower == targetFps && it.upper == targetFps }?.let { return it }
        return ranges.filter { it.upper >= targetFps }.maxByOrNull { it.lower }
            ?: ranges.maxByOrNull { it.upper }
    }

    private fun applyParamsToBuilder(builder: CaptureRequest.Builder) {
        val caps = activeCaps ?: return
        val cfg = activeConfig

        // Disable EIS (video stabilization) — it adds 1-2 frames of crop/buffer latency.
        builder.set(CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE, CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF)

        // Apply highest-quality hardware ISP processing supported by this sensor.
        caps.noiseReductionMode?.let { builder.set(CaptureRequest.NOISE_REDUCTION_MODE, it) }
        caps.edgeMode?.let { builder.set(CaptureRequest.EDGE_MODE, it) }
        caps.aberrationMode?.let { builder.set(CaptureRequest.COLOR_CORRECTION_ABERRATION_MODE, it) }
        caps.hotPixelMode?.let { builder.set(CaptureRequest.HOT_PIXEL_MODE, it) }
        caps.shadingMode?.let { builder.set(CaptureRequest.SHADING_MODE, it) }
        caps.antibandingMode?.let { builder.set(CaptureRequest.CONTROL_AE_ANTIBANDING_MODE, it) }

        pickTargetFpsRange(caps, cfg.fps)?.let {
            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, it)
        }

        val clampedExp = if (caps.exposureRange.first <= caps.exposureRange.last) {
            cfg.exposureIndex.coerceIn(caps.exposureRange.first, caps.exposureRange.last)
        } else 0
        builder.set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, clampedExp)

        val clampedZoom = cfg.zoom.coerceIn(caps.zoomRange.start, caps.zoomRange.endInclusive)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            builder.set(CaptureRequest.CONTROL_ZOOM_RATIO, clampedZoom)
        } else {
            try {
                val chars = cameraManager.getCameraCharacteristics(caps.cameraId)
                val active = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
                if (active != null && clampedZoom > 1.0f) {
                    val cropW = (active.width() / clampedZoom).toInt()
                    val cropH = (active.height() / clampedZoom).toInt()
                    val x = (active.width() - cropW) / 2
                    val y = (active.height() - cropH) / 2
                    builder.set(CaptureRequest.SCALER_CROP_REGION, Rect(x, y, x + cropW, y + cropH))
                } else {
                    builder.set(CaptureRequest.SCALER_CROP_REGION, active)
                }
            } catch (_: Exception) {
            }
        }

        if (cfg.autofocus || !caps.hasManualFocus) {
            builder.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
        } else {
            builder.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_OFF)
            builder.set(CaptureRequest.LENS_FOCUS_DISTANCE, cfg.focusDistance * caps.maxFocusDistance)
        }

        if (caps.hasFlash) {
            builder.set(
                CaptureRequest.FLASH_MODE,
                if (cfg.flashEnabled) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF
            )
        }
    }

    private fun applyRepeatingParams() {
        val h = cameraHandler ?: return
        h.post {
            val session = captureSession ?: return@post
            val builder = previewRequestBuilder ?: return@post
            try {
                applyParamsToBuilder(builder)
                session.setRepeatingRequest(builder.build(), null, h)
            } catch (e: Exception) {
                Log.w("AWA-CAM", "applyRepeatingParams failed: ${e.message}")
            }
        }
    }

    private fun startDrainThread(codec: MediaCodec, gen: Int) {
        draining = true
        statsWindowStartNs = System.nanoTime()
        statsFrames = 0
        statsBytes = 0L
        statsLagSumMs = 0.0
        statsLagCount = 0
        lastEncLogNs = statsWindowStartNs
        totalEncodedFrames.set(0)

        drainThread = Thread({
            val info = MediaCodec.BufferInfo()
            while (draining && running && sessionGeneration.get() == gen) {
                val outIdx = try {
                    codec.dequeueOutputBuffer(info, 25_000L)
                } catch (e: Exception) {
                    if (draining && running) Log.w("AWA-ENC", "dequeueOutputBuffer failed: ${e.message}")
                    break
                }

                when {
                    outIdx == MediaCodec.INFO_TRY_AGAIN_LATER -> continue
                    outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                        val fmt = codec.outputFormat
                        Log.i("AWA-ENC", "Output format: $fmt")
                        // Extract csd-0 (+ csd-1 for H.264) if encoder emits them via format instead of BUFFER_FLAG_CODEC_CONFIG
                        val csd = extractCsd(fmt)
                        if (csd != null && csd.isNotEmpty()) {
                            rawServer.broadcastConfig(csd, 0L)
                        }
                    }
                    outIdx >= 0 -> {
                        try {
                            val buf = codec.getOutputBuffer(outIdx)
                            if (buf != null && info.size > 0) {
                                val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                                val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0

                                if (isConfig) {
                                    buf.position(info.offset)
                                    buf.limit(info.offset + info.size)
                                    val bytes = ByteArray(info.size)
                                    buf.get(bytes)
                                    rawServer.broadcastConfig(bytes, info.presentationTimeUs)
                                } else {
                                    val rot = activeConfig.rotationCode
                                    val rotChanged = (rot != lastSentRotation)
                                    lastSentRotation = rot
                                    // Avoid allocating/copying ~180KB per 4K frame when no client is attached.
                                    if (rawServer.clientCount.get() > 0) {
                                        buf.position(info.offset)
                                        buf.limit(info.offset + info.size)
                                        val bytes = ByteArray(info.size)
                                        buf.get(bytes)
                                        rawServer.broadcastFrame(bytes, info.presentationTimeUs, isKey, rotChanged)
                                    }
                                    totalEncodedFrames.incrementAndGet()
                                    statsFrames++
                                    statsBytes += info.size

                                    val now = System.nanoTime()
                                    val lagMs = (now / 1000L - info.presentationTimeUs) / 1000.0
                                    if (lagMs in 0.0..5000.0) {
                                        statsLagSumMs += lagMs
                                        statsLagCount++
                                    }
                                    val elapsedNs = now - statsWindowStartNs
                                    if (elapsedNs >= 1_000_000_000L) {
                                        val sec = elapsedNs / 1e9
                                        val fps = (statsFrames / sec).toFloat()
                                        val bps = ((statsBytes * 8.0) / sec).toLong()
                                        if (now - lastEncLogNs >= 2_000_000_000L) {
                                            val avgLag = if (statsLagCount > 0) statsLagSumMs / statsLagCount else -1.0
                                            Log.i(
                                                "AWA-ENC",
                                                "stats ${String.format("%.1f", fps)}fps ${bps / 1000}kbps encLag=${String.format("%.1f", avgLag)}ms dropped=${rawServer.droppedFrames.get()}"
                                            )
                                            lastEncLogNs = now
                                        }
                                        statsWindowStartNs = now
                                        statsFrames = 0
                                        statsBytes = 0L
                                        statsLagSumMs = 0.0
                                        statsLagCount = 0
                                        onTelemetry(fps, bps)
                                    }
                                }
                            }
                        } finally {
                            try {
                                codec.releaseOutputBuffer(outIdx, false)
                            } catch (_: Exception) {
                            }
                        }
                    }
                }
            }
            Log.d("AWA-ENC", "Drain thread exiting (gen=$gen, frames=${totalEncodedFrames.get()})")
        }, "AWA-EncoderDrain").apply {
            priority = Thread.MAX_PRIORITY - 1
            isDaemon = true
            start()
        }
    }

    private fun extractCsd(fmt: MediaFormat): ByteArray? {
        val csd0: ByteBuffer? = try { fmt.getByteBuffer("csd-0") } catch (_: Exception) { null }
        val csd1: ByteBuffer? = try { fmt.getByteBuffer("csd-1") } catch (_: Exception) { null }
        if (csd0 == null && csd1 == null) return null
        val b0 = csd0?.duplicate()?.let { d -> ByteArray(d.remaining()).also { d.get(it) } } ?: ByteArray(0)
        val b1 = csd1?.duplicate()?.let { d -> ByteArray(d.remaining()).also { d.get(it) } } ?: ByteArray(0)
        return b0 + b1
    }
}
