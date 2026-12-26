package com.sjbtechnologies.awa.viewModel

import android.content.Context
import android.os.SystemClock
import android.util.Size
import android.view.MotionEvent
import android.view.Surface
import android.view.View
import androidx.camera.core.CameraSelector
import androidx.compose.runtime.State
import androidx.compose.runtime.mutableStateOf
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.sjbtechnologies.awa.AwaStreamHost
import com.sjbtechnologies.awa.server.VideoStreamServer
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch

/**
 * Thin Compose-state adapter over [AwaStreamHost]. All camera, encoder, and TCP streaming
 * state lives in the process-scoped host so backgrounding or screen-off never tears it down.
 */
class CameraViewModel : ViewModel() {

    enum class FocusMode {
        AUTO,
        MANUAL
    }

    enum class StreamResolution(
        val size: Size,
        val label: String
    ) {
        P480(Size(640, 480), "640x480 (480p)"),
        P720(Size(1280, 720), "1280x720 (720p)"),
        P1080(Size(1920, 1080), "1920x1080 (1080p)"),
        P1440(Size(2560, 1440), "2560x1440 (2K)"),
        P2160(Size(3840, 2160), "3840x2160 (4K)");

        companion object {
            fun fromString(str: String): StreamResolution? {
                val clean = str.trim().lowercase()
                return entries.firstOrNull {
                    val resKey = "${it.size.width}x${it.size.height}"
                    clean == resKey || clean.contains(resKey) || clean == it.name.lowercase()
                }
            }
        }
    }

    data class CameraSettings(
        val lensFacing: Int = CameraSelector.LENS_FACING_BACK,
        val resolution: StreamResolution = StreamResolution.P720,
        val fps: Int = 30,
        val zoom: Float = 1.0f,
        val focusMode: FocusMode = FocusMode.AUTO,
        val focusDistance: Float = 0f,
        val isFlashEnabled: Boolean = false,
        val exposureIndex: Int = 0,
        val exposureRange: IntRange = 0..0,
        val hasFlashUnit: Boolean = false,
        val rotationMode: String = "auto",
        val videoCodec: String = "h264",
        val screenOffStreaming: Boolean = true
    )

    private val _supportedResolutions = mutableStateOf<List<StreamResolution>>(StreamResolution.entries)
    val supportedResolutions: State<List<StreamResolution>> = _supportedResolutions

    private val _isPreviewActive = mutableStateOf(false)
    val isPreviewActive: State<Boolean> = _isPreviewActive

    private val _isServerRunning = mutableStateOf(false)
    val isServerRunning: State<Boolean> = _isServerRunning

    private val _showLocalPreview = mutableStateOf(true)
    val showLocalPreview: State<Boolean> = _showLocalPreview

    private val _settings = mutableStateOf(CameraSettings())
    val settings: State<CameraSettings> = _settings

    private val _lastInteractionMs = mutableStateOf(SystemClock.uptimeMillis())
    val lastInteractionMs: State<Long> = _lastInteractionMs

    private var observed = false

    fun initialize(context: Context) {
        AwaStreamHost.ensureInitialized(context)
        if (!observed) {
            observed = true
            viewModelScope.launch {
                AwaStreamHost.state.collectLatest { h ->
                    val res = StreamResolution.fromString("${h.width}x${h.height}") ?: StreamResolution.P720
                    _settings.value = CameraSettings(
                        lensFacing = if (h.isFront) CameraSelector.LENS_FACING_FRONT else CameraSelector.LENS_FACING_BACK,
                        resolution = res,
                        fps = h.fps,
                        zoom = h.zoom,
                        focusMode = if (h.autofocus) FocusMode.AUTO else FocusMode.MANUAL,
                        focusDistance = h.focusDistance,
                        isFlashEnabled = h.flashEnabled,
                        exposureIndex = h.exposureIndex,
                        exposureRange = h.exposureLower..h.exposureUpper,
                        hasFlashUnit = h.hasFlash,
                        rotationMode = h.rotationMode,
                        videoCodec = h.videoCodec,
                        screenOffStreaming = h.screenOffStreaming
                    )
                    _supportedResolutions.value = h.supportedResolutions
                        .mapNotNull { StreamResolution.fromString(it) }
                        .ifEmpty { listOf(StreamResolution.P720) }
                    _isServerRunning.value = h.isStreaming
                    _isPreviewActive.value = h.isPreviewActive
                }
            }
        }
        val cur = AwaStreamHost.state.value
        if (cur.streamRequested && !cur.isStreaming) {
            AwaStreamHost.startStreaming()
        }
    }

    fun attachPreviewSurface(surface: Surface?) {
        AwaStreamHost.attachPreviewSurface(surface)
    }

    fun toggleServer() {
        AwaStreamHost.toggleStreaming()
    }

    fun pauseCamera() {
        AwaStreamHost.onActivityPaused()
    }

    fun resumeCamera() {
        AwaStreamHost.onActivityResumed()
    }

    fun notifyScreenTapped() {
        _showLocalPreview.value = true
        _lastInteractionMs.value = SystemClock.uptimeMillis()
    }

    fun tapToFocus(view: View, event: MotionEvent) {
        if (view.width > 0 && view.height > 0) {
            AwaStreamHost.tapToFocus(event.x / view.width, event.y / view.height)
        }
    }

    fun toggleFocusMode() {
        val nextAuto = _settings.value.focusMode != FocusMode.AUTO
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(autofocus = nextAuto))
    }

    fun setFocusDistance(distance: Float) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(focus_distance = distance * 1000f))
    }

    fun switchCamera() {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(switchCamera = true))
    }

    fun toggleFlash() {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(flash = !_settings.value.isFlashEnabled))
    }

    fun setVideoCodec(codec: String) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(video_codec = codec))
    }

    fun setResolution(res: StreamResolution) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(resolution_str = "${res.size.width}x${res.size.height}"))
    }

    fun setFps(fps: Int) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(fps = fps))
    }

    fun setRotation(mode: String) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(rotation = mode))
    }

    fun setExposure(index: Int) {
        updateAndBroadcast(VideoStreamServer.SettingsUpdateRequest(exposure_index = index))
    }

    private fun updateAndBroadcast(req: VideoStreamServer.SettingsUpdateRequest) {
        AwaStreamHost.applyUpdate(req)
        viewModelScope.launch { VideoStreamServer.broadcastSettingsUpdate() }
    }
}
