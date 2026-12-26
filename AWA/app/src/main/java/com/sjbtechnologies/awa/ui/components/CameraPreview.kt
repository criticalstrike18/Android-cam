package com.sjbtechnologies.awa.ui.components

import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.viewinterop.AndroidView
import com.sjbtechnologies.awa.viewModel.CameraViewModel

/**
 * Plain zero-GL SurfaceView preview bound directly as an optional secondary Camera2 target.
 * When the screen turns off or the Activity backgrounds, the surface detaches cleanly
 * without interrupting the direct Camera2 -> MediaCodec encoder surface.
 */
@Composable
fun Preview(
    viewModel: CameraViewModel,
    modifier: Modifier = Modifier
) {
    val settings by viewModel.settings
    var holderRef by remember { mutableStateOf<SurfaceHolder?>(null) }

    AndroidView(
        modifier = modifier,
        factory = { ctx ->
            SurfaceView(ctx).apply {
                holder.setFixedSize(settings.resolution.size.width, settings.resolution.size.height)
                holder.addCallback(object : SurfaceHolder.Callback {
                    override fun surfaceCreated(holder: SurfaceHolder) {
                        holderRef = holder
                        viewModel.attachPreviewSurface(holder.surface)
                    }

                    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
                        holderRef = holder
                        viewModel.attachPreviewSurface(holder.surface)
                    }

                    override fun surfaceDestroyed(holder: SurfaceHolder) {
                        if (holderRef === holder) {
                            holderRef = null
                        }
                        viewModel.attachPreviewSurface(null)
                    }
                })
                setOnTouchListener { view, event ->
                    if (event.action == MotionEvent.ACTION_UP) {
                        viewModel.tapToFocus(view, event)
                        viewModel.notifyScreenTapped()
                    }
                    true
                }
            }
        },
        update = { sv ->
            sv.holder.setFixedSize(settings.resolution.size.width, settings.resolution.size.height)
        },
        onRelease = {
            holderRef = null
            viewModel.attachPreviewSurface(null)
        }
    )

    DisposableEffect(Unit) {
        onDispose {
            holderRef = null
            viewModel.attachPreviewSurface(null)
        }
    }
}
