package com.sjbtechnologies.awa

import android.content.Context
import android.util.Log
import android.util.Size
import android.view.OrientationEventListener
import android.view.Surface
import com.sjbtechnologies.awa.camera.AwaCameraEngine
import com.sjbtechnologies.awa.server.VideoStreamServer
import com.sjbtechnologies.awa.stream.RawStreamServer
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/**
 * Process-scoped owner of the direct Camera2 -> MediaCodec engine, raw framed TCP
 * server (port 8555), and HTTP/WS control server (port 8080).
 *
 * Holding the pipeline here (instead of inside an Activity ViewModel) means turning the
 * screen off, rotating the device, or swiping the Activity away never interrupts encoding.
 */
object AwaStreamHost {

    data class HostState(
        val isFront: Boolean = false,
        val width: Int = 1280,
        val height: Int = 720,
        val fps: Int = 30,
        val videoCodec: String = "h265",
        val bitrateKbps: Int = 0, // 0 = auto ladder
        val zoom: Float = 1.0f,
        val exposureIndex: Int = 0,
        val exposureLower: Int = 0,
        val exposureUpper: Int = 0,
        val zoomMin: Float = 1.0f,
        val zoomMax: Float = 5.0f,
        val hasFlash: Boolean = false,
        val flashEnabled: Boolean = false,
        val autofocus: Boolean = true,
        val focusDistance: Float = 0f,
        val hasManualFocus: Boolean = true,
        val rotationMode: String = "auto",
        val effectiveRotationDeg: Int = 0,
        val screenOffStreaming: Boolean = true,
        val supportedResolutions: List<String> = listOf("640x480", "1280x720", "1920x1080", "2560x1440", "3840x2160"),
        val supportedFps: List<Int> = listOf(15, 30),
        val isStreaming: Boolean = false,
        val isPreviewActive: Boolean = false,
        val streamRequested: Boolean = true,
        val actualFps: Float = 0f,
        val actualBitrateBps: Long = 0L,
        val encoderName: String = "",
        val encoderProfile: String = "",
        val clientCount: Int = 0
    )

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    private val _state = MutableStateFlow(HostState())
    val state: StateFlow<HostState> = _state.asStateFlow()

    @Volatile private var initialized = false
    private var appContext: Context? = null
    private var engine: AwaCameraEngine? = null
    private var rawServer: RawStreamServer? = null
    private var orientationListener: OrientationEventListener? = null
    private var recoveryJob: Job? = null
    private var recoveryAttempts = 0
    private var idlePauseJob: Job? = null
    @Volatile private var autoPaused = false
    @Volatile private var deviceOrientationDeg = 0
    @Volatile private var sensorOrientationDeg = 90

    fun ensureInitialized(context: Context, autoPauseInitially: Boolean = false) {
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            val app = context.applicationContext
            appContext = app
            if (autoPauseInitially) {
                autoPaused = true
            }

            val rs = RawStreamServer(
                port = RawStreamServer.DEFAULT_PORT,
                onClientConnected = {
                    val count = rawServer?.clientCount?.get() ?: 0
                    _state.update { it.copy(clientCount = count) }
                    cancelIdlePause()
                    if ((autoPaused || !_state.value.isStreaming) && _state.value.streamRequested) {
                        Log.i("AWA", "Client connected — waking camera from idle auto-pause")
                        scope.launch { startStreaming() }
                    }
                },
                onClientDisconnected = {
                    val count = rawServer?.clientCount?.get() ?: 0
                    _state.update { it.copy(clientCount = count) }
                    maybeScheduleIdlePause()
                },
                onKeyframeNeeded = {
                    if (!autoPaused) {
                        engine?.requestSyncFrame()
                    }
                }
            )
            rawServer = rs
            rs.start()

            val eng = AwaCameraEngine(
                context = app,
                rawServer = rs,
                onStateChanged = { running, w, h, encName, encProfile ->
                    if (running) {
                        recoveryAttempts = 0
                        recoveryJob?.cancel()
                        recoveryJob = null
                        autoPaused = false
                    }
                    _state.update {
                        it.copy(
                            isStreaming = running,
                            width = w,
                            height = h,
                            encoderName = encName,
                            encoderProfile = encProfile
                        )
                    }
                    if (running) {
                        maybeScheduleIdlePause()
                    }
                    scope.launch { VideoStreamServer.broadcastSettingsUpdate() }
                },
                onTelemetry = { fps, bps ->
                    _state.update { it.copy(actualFps = fps, actualBitrateBps = bps) }
                },
                onPreviewActive = { active ->
                    _state.update { it.copy(isPreviewActive = active) }
                    if (active) {
                        cancelIdlePause()
                    } else {
                        maybeScheduleIdlePause()
                    }
                },
                onFatalError = { reason ->
                    scheduleRecovery(reason)
                }
            )
            engine = eng

            orientationListener = object : OrientationEventListener(app) {
                override fun onOrientationChanged(orientation: Int) {
                    if (orientation == ORIENTATION_UNKNOWN) return
                    val snapped = when (orientation) {
                        in 45..134 -> 90
                        in 135..224 -> 180
                        in 225..314 -> 270
                        else -> 0
                    }
                    if (snapped != deviceOrientationDeg) {
                        deviceOrientationDeg = snapped
                        if (_state.value.rotationMode == "auto") {
                            pushEffectiveRotation()
                        }
                    }
                }
            }.apply { enable() }

            refreshCaps(_state.value.isFront)
            wireControlServer()
            VideoStreamServer.start(8080)
            initialized = true
        }
    }

    private fun refreshCaps(isFront: Boolean) {
        val eng = engine ?: return
        val caps = try {
            eng.queryCaps(isFront)
        } catch (e: Exception) {
            Log.e("AWA", "queryCaps failed: ${e.message}")
            return
        }
        sensorOrientationDeg = caps.sensorOrientation
        val resList = caps.supportedSizes.map { "${it.width}x${it.height}" }
        val s = _state.value
        val newZoom = s.zoom.coerceIn(caps.zoomRange.start, caps.zoomRange.endInclusive)
        val newExp = if (caps.exposureRange.first <= caps.exposureRange.last) {
            s.exposureIndex.coerceIn(caps.exposureRange.first, caps.exposureRange.last)
        } else 0
        _state.value = s.copy(
            isFront = isFront,
            hasFlash = caps.hasFlash,
            exposureLower = caps.exposureRange.first,
            exposureUpper = caps.exposureRange.last,
            exposureIndex = newExp,
            zoomMin = caps.zoomRange.start,
            zoomMax = caps.zoomRange.endInclusive,
            zoom = newZoom,
            hasManualFocus = caps.hasManualFocus,
            supportedResolutions = resList,
            supportedFps = caps.supportedFps,
            effectiveRotationDeg = computeEffectiveRotationDeg(s.rotationMode, isFront)
        )
    }

    /**
     * Upright clockwise rotation (degrees) for the desktop to apply to raw sensor frames.
     * Direct Camera2 -> MediaCodec encodes raw sensor orientation with zero phone GPU pass.
     */
    private fun computeEffectiveRotationDeg(mode: String, isFront: Boolean): Int {
        if (mode != "auto") {
            return (mode.toIntOrNull() ?: 0).mod(360)
        }
        return if (isFront) {
            (sensorOrientationDeg + deviceOrientationDeg).mod(360)
        } else {
            (sensorOrientationDeg - deviceOrientationDeg + 360).mod(360)
        }
    }

    private fun rotationDegToCode(deg: Int): Byte = when (((deg % 360) + 360) % 360) {
        90 -> 1
        180 -> 2
        270 -> 3
        else -> 0
    }

    private fun pushEffectiveRotation() {
        val s = _state.value
        val deg = computeEffectiveRotationDeg(s.rotationMode, s.isFront)
        _state.update { it.copy(effectiveRotationDeg = deg) }
        engine?.updateRotation(rotationDegToCode(deg))
    }

    private fun wireControlServer() {
        VideoStreamServer.featuresProvider = {
            val s = _state.value
            VideoStreamServer.FeaturesResponse(
                resolutions = s.supportedResolutions,
                manual_focus = s.hasManualFocus,
                exposure_lower = s.exposureLower,
                exposure_upper = s.exposureUpper,
                has_zoom = true,
                zoom_max = s.zoomMax,
                zoom_min = s.zoomMin,
                stream_protocol = "raw_tcp",
                server_port = 8080,
                stream_port = RawStreamServer.DEFAULT_PORT,
                rtsp_port = null,
                current_rotation = s.rotationMode,
                available_codecs = listOf("h264", "h265"),
                available_fps = s.supportedFps
            )
        }

        VideoStreamServer.settingsProvider = {
            val s = _state.value
            VideoStreamServer.SettingsResponse(
                camera = if (s.isFront) "front" else "back",
                resolution_str = "${s.width}x${s.height}",
                zoom = s.zoom,
                focus_mode = if (s.autofocus) 0 else 1,
                focus_distance = s.focusDistance * 1000f,
                exposure_index = s.exposureIndex,
                autofocus = s.autofocus,
                stream_quality = 80,
                flash = s.flashEnabled,
                has_flash_unit = s.hasFlash,
                stream_protocol = "raw_tcp",
                stream_port = RawStreamServer.DEFAULT_PORT,
                rotation = s.effectiveRotationDeg.toString(),
                video_codec = s.videoCodec,
                supported_resolutions = s.supportedResolutions,
                fps = s.fps,
                screen_off_streaming = s.screenOffStreaming,
                bitrate_kbps = s.bitrateKbps,
                actual_bitrate_bps = s.actualBitrateBps,
                actual_fps = s.actualFps,
                encoder_name = s.encoderName,
                encoder_profile = s.encoderProfile,
                dropped_frames = rawServer?.droppedFrames?.get() ?: 0L
            )
        }

        VideoStreamServer.onSettingsUpdated = { req ->
            applyUpdate(req)
            null
        }
    }

    private fun parseSize(str: String): Size? {
        val clean = str.trim().lowercase()
        return when {
            clean == "p480" || clean.contains("640x480") -> Size(640, 480)
            clean == "p720" || clean.contains("1280x720") -> Size(1280, 720)
            clean == "p1080" || clean.contains("1920x1080") -> Size(1920, 1080)
            clean == "p1440" || clean.contains("2560x1440") -> Size(2560, 1440)
            clean == "p2160" || clean.contains("3840x2160") -> Size(3840, 2160)
            else -> null
        }
    }

    private fun scheduleRecovery(reason: String) {
        if (!_state.value.streamRequested) return
        if (recoveryAttempts >= 5) {
            Log.e("AWA", "Giving up auto-recovery after $recoveryAttempts attempts ($reason)")
            return
        }
        val attempt = ++recoveryAttempts
        val delayMs = (1500L * attempt).coerceAtMost(4500L)
        Log.w("AWA", "Scheduling camera auto-recovery #$attempt in ${delayMs}ms ($reason)")
        recoveryJob?.cancel()
        recoveryJob = scope.launch {
            delay(delayMs)
            val s = _state.value
            if (s.streamRequested && !s.isStreaming) {
                Log.i("AWA", "Auto-recovering camera stream (attempt #$attempt)")
                startStreaming()
            }
        }
    }

    private fun cancelIdlePause() {
        idlePauseJob?.cancel()
        idlePauseJob = null
    }

    /**
     * Stops Camera2 + Spectra ISP + MediaCodec after 10s when there are zero TCP
     * clients and no on-device preview attached, dropping idle heat/power to ~0%
     * without touching USB charging. Wakes immediately on client connect, preview
     * attach, or `/control`.
     */
    private fun maybeScheduleIdlePause() {
        val s = _state.value
        val hasClients = (rawServer?.clientCount?.get() ?: 0) > 0
        if (!s.streamRequested || !s.isStreaming || hasClients || s.isPreviewActive) {
            cancelIdlePause()
            return
        }
        if (idlePauseJob?.isActive == true) return
        idlePauseJob = scope.launch {
            delay(10_000L)
            val now = _state.value
            val stillClients = (rawServer?.clientCount?.get() ?: 0) > 0
            if (now.streamRequested && now.isStreaming && !stillClients && !now.isPreviewActive) {
                Log.i("AWA", "Idle auto-pause: 0 clients & preview off for 10s — pausing Camera2/ISP")
                autoPaused = true
                engine?.stop()
            }
        }
    }

    fun startStreaming() {
        val app = appContext ?: return
        val eng = engine ?: return
        cancelIdlePause()
        recoveryJob?.cancel()
        recoveryJob = null
        autoPaused = false
        val s = _state.value
        val rotDeg = computeEffectiveRotationDeg(s.rotationMode, s.isFront)
        _state.update { it.copy(streamRequested = true, effectiveRotationDeg = rotDeg) }
        StreamService.start(app)
        eng.start(
            AwaCameraEngine.EngineConfig(
                isFront = s.isFront,
                width = s.width,
                height = s.height,
                fps = s.fps,
                isHevc = s.videoCodec == "h265" || s.videoCodec == "hevc",
                bitrateKbpsOverride = s.bitrateKbps.takeIf { it > 0 },
                zoom = s.zoom,
                exposureIndex = s.exposureIndex,
                autofocus = s.autofocus,
                focusDistance = s.focusDistance,
                flashEnabled = s.flashEnabled,
                rotationCode = rotationDegToCode(rotDeg)
            )
        )
    }

    fun stopStreaming() {
        cancelIdlePause()
        recoveryJob?.cancel()
        recoveryJob = null
        recoveryAttempts = 0
        autoPaused = false
        _state.update { it.copy(streamRequested = false, isStreaming = false, isPreviewActive = false) }
        engine?.stop()
        appContext?.let { StreamService.stop(it) }
        scope.launch { VideoStreamServer.broadcastSettingsUpdate() }
    }

    fun toggleStreaming() {
        if (_state.value.isStreaming || _state.value.streamRequested) {
            stopStreaming()
        } else {
            startStreaming()
        }
    }

    fun attachPreviewSurface(surface: Surface?) {
        if (surface != null) {
            cancelIdlePause()
            if (autoPaused && _state.value.streamRequested) {
                startStreaming()
            }
        }
        engine?.attachPreviewSurface(surface)
        if (surface == null) {
            maybeScheduleIdlePause()
        }
    }

    fun tapToFocus(normX: Float, normY: Float) {
        engine?.tapToFocus(normX, normY)
        _state.update { it.copy(autofocus = true) }
    }

    fun applyUpdate(req: VideoStreamServer.SettingsUpdateRequest) {
        var needsRestart = false
        var s = _state.value

        req.camera?.let {
            val front = it.equals("front", ignoreCase = true)
            if (front != s.isFront) {
                refreshCaps(front)
                s = _state.value
                needsRestart = true
            }
        }
        req.switchCamera?.let {
            if (it && req.camera == null) {
                refreshCaps(!s.isFront)
                s = _state.value
                needsRestart = true
            }
        }
        req.resolution_str?.let { resStr ->
            parseSize(resStr)?.let { sz ->
                if (sz.width != s.width || sz.height != s.height) {
                    s = s.copy(width = sz.width, height = sz.height)
                    needsRestart = true
                }
            }
        }
        req.video_codec?.let { c ->
            val norm = if (c.equals("h265", true) || c.equals("hevc", true)) "h265" else "h264"
            if (norm != s.videoCodec) {
                s = s.copy(videoCodec = norm)
                needsRestart = true
            }
        }
        req.fps?.let { f ->
            val snapped = when {
                f <= 20 -> 15
                f >= 50 && s.supportedFps.contains(60) -> 60
                else -> 30
            }
            if (snapped != s.fps) {
                s = s.copy(fps = snapped)
                needsRestart = true
            }
        }
        req.bitrate_kbps?.let { bk ->
            val clamped = if (bk <= 0) 0 else bk.coerceIn(500, 80_000)
            if (clamped != s.bitrateKbps) {
                s = s.copy(bitrateKbps = clamped)
                needsRestart = true
            }
        }
        req.screen_off_streaming?.let {
            s = s.copy(screenOffStreaming = it)
        }
        req.rotation?.let { r ->
            val norm = r.trim().lowercase()
            if (norm in setOf("auto", "0", "90", "180", "270")) {
                s = s.copy(
                    rotationMode = norm,
                    effectiveRotationDeg = computeEffectiveRotationDeg(norm, s.isFront)
                )
            }
        }
        req.zoom?.let { z ->
            val clamped = z.coerceIn(s.zoomMin, s.zoomMax)
            s = s.copy(zoom = clamped)
            if (!needsRestart) engine?.updateZoom(clamped)
        }
        req.exposure_index?.let { e ->
            val clamped = if (s.exposureLower <= s.exposureUpper) {
                e.coerceIn(s.exposureLower, s.exposureUpper)
            } else e
            s = s.copy(exposureIndex = clamped)
            if (!needsRestart) engine?.updateExposure(clamped)
        }
        req.flash?.let { f ->
            s = s.copy(flashEnabled = f)
            if (!needsRestart) engine?.updateFlash(f)
        }
        req.focus_distance?.let { d ->
            val norm = (d / 1000f).coerceIn(0f, 1f)
            s = s.copy(focusDistance = norm, autofocus = false)
            if (!needsRestart) engine?.updateFocus(false, norm)
        }
        req.focus_mode?.let { m ->
            val af = (m == 0)
            s = s.copy(autofocus = af)
            if (!needsRestart) engine?.updateFocus(af, s.focusDistance)
        }
        req.autofocus?.let { af ->
            s = s.copy(autofocus = af)
            if (!needsRestart) engine?.updateFocus(af, s.focusDistance)
        }

        _state.value = s
        if (s.streamRequested && !s.isStreaming) {
            needsRestart = true
        }
        if (req.rotation != null && !needsRestart) {
            pushEffectiveRotation()
        }
        if (needsRestart && s.streamRequested) {
            startStreaming()
        }
    }

    fun onActivityPaused() {
        // Always detach the display preview surface when backgrounded or screen turns off.
        // If screenOffStreaming is enabled, Camera2 + MediaCodec keep running headless!
        attachPreviewSurface(null)
        if (!_state.value.screenOffStreaming && _state.value.isStreaming) {
            stopStreaming()
        }
    }

    fun onActivityResumed() {
        if (StreamServiceStop.consumeStop()) {
            stopStreaming()
            return
        }
        val s = _state.value
        if (s.streamRequested && !s.isStreaming) {
            startStreaming()
        }
    }
}
