package dev.harw.mobile

import android.Manifest
import android.content.pm.PackageManager
import android.util.Size
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.multi.qrcode.QRCodeMultiReader
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

// Only invoked by the explicit Add Status Hub action. The caller owns the
// original profile visit and must still review this as an untrusted file.
@Composable
internal fun StatusHubQrScanner(onDecoded: (String) -> Unit, onDismiss: () -> Unit) {
    val context = LocalContext.current
    val open = remember { AtomicBoolean(true) }
    val close = { if (open.compareAndSet(true, false)) onDismiss() }
    var allowed by remember {
        mutableStateOf(ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED)
    }
    var message by remember { mutableStateOf(R.string.status_hub_scan_hint) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        allowed = granted
        if (!granted) message = R.string.status_hub_scan_unavailable
    }
    LaunchedEffect(Unit) {
        if (!allowed) permission.launch(Manifest.permission.CAMERA)
    }

    Dialog(
        onDismissRequest = close,
        properties = DialogProperties(usePlatformDefaultWidth = false, securePolicy = SecureFlagPolicy.SecureOn),
    ) {
        Surface(Modifier.fillMaxSize()) {
            Column {
                HarwHeader(stringResource(R.string.status_hub_scan_title), onBack = close) {}
                Text(stringResource(message), Modifier.padding(16.dp))
                if (allowed) StatusHubCamera(
                    Modifier.fillMaxWidth().weight(1f),
                    onIssue = { message = it },
                    onRead = { if (open.compareAndSet(true, false)) onDecoded(it) },
                )
            }
        }
    }
}

@Composable
private fun StatusHubCamera(modifier: Modifier, onIssue: (Int) -> Unit, onRead: (String) -> Unit) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current
    val view = remember { PreviewView(context).apply {
        implementationMode = PreviewView.ImplementationMode.COMPATIBLE
        scaleType = PreviewView.ScaleType.FIT_CENTER
    } }
    DisposableEffect(lifecycle, view) {
        val main = ContextCompat.getMainExecutor(context)
        val worker = Executors.newSingleThreadExecutor()
        val preview = Preview.Builder().build().apply { setSurfaceProvider(view.surfaceProvider) }
        // Dense one-key QRs need more pixels than the default VGA analysis.
        val strategy = ResolutionStrategy(Size(1280, 960), ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER)
        val analysis = ImageAnalysis.Builder()
            .setResolutionSelector(ResolutionSelector.Builder().setResolutionStrategy(strategy).build())
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
            .build()
        var disposed = false
        var rejected = false
        var provider: ProcessCameraProvider? = null
        analysis.setAnalyzer(worker) { image ->
            try {
                val plane = image.planes[0]
                if (image.width !in 1..4096 || image.height !in 1..4096 ||
                    plane.pixelStride != 1 || plane.rowStride !in image.width..8192
                ) return@setAnalyzer
                val result = readStatusHubFrame(yPlaneBytes(plane.buffer), image.width, image.height, plane.rowStride)
                if (result != null || !rejected) {
                    rejected = true
                    main.execute {
                        if (!disposed && lifecycle.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) {
                            if (result == null) onIssue(R.string.status_hub_scan_invalid) else onRead(result)
                        }
                    }
                }
            } catch (_: ReaderException) {
                // No readable QR in this frame.
            } catch (_: RuntimeException) {
                // A malformed frame is never logged or forwarded to another decoder.
            } finally {
                image.close()
            }
        }
        try {
            val camera = ProcessCameraProvider.getInstance(context)
            camera.addListener({
                if (!disposed) try {
                    provider = camera.get().also {
                        it.bindToLifecycle(lifecycle, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                    }
                } catch (_: Exception) {
                    onIssue(R.string.status_hub_scan_unavailable)
                }
            }, main)
        } catch (_: Exception) {
            onIssue(R.string.status_hub_scan_unavailable)
        }
        onDispose {
            disposed = true
            analysis.clearAnalyzer()
            provider?.unbind(preview, analysis)
            worker.shutdown()
        }
    }
    AndroidView(factory = { view }, modifier = modifier)
}

internal fun readStatusHubFrame(data: ByteArray, width: Int, height: Int, stride: Int): String? {
    require(width in 1..4096 && height in 1..4096 && stride in width..8192)
    require(data.size >= (height - 1) * stride + width)
    val pixels = PlanarYUVLuminanceSource(data, stride, height, 0, 0, width, height, false)
    // A dense public key can contain an extra finder-like pattern. Verify all
    // candidate triples instead of stopping at the first one. Never choose
    // between different codes in the camera view.
    val frame = BinaryBitmap(HybridBinarizer(pixels))
    val code = QRCodeMultiReader().decodeMultiple(frame, mapOf(DecodeHintType.TRY_HARDER to true))
        .singleOrNull() ?: return null
    return StatusHubQr.decode(code.text)
}
