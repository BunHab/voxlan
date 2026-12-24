package app.voxlan

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.YuvImage
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.display.DisplayManager
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.util.Range
import android.util.Size
import android.view.Display
import java.io.ByteArrayOutputStream
import kotlin.math.abs

/** Pictures about [height] tall from one of the phone's cameras, turned upright and squeezed to JPEG. */
class Camera(context: Context, private val front: Boolean, private val height: Int, private val quality: Int) {
    private val manager = context.getSystemService(CameraManager::class.java)
    private val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
    private val thread = HandlerThread("voxlan-camera").apply { start() }
    private val handler = Handler(thread.looper)
    private var reader: ImageReader? = null
    private var speed: Range<Int>? = null
    private var device: CameraDevice? = null
    private var sensor = 0
    @Volatile private var closed = false

    private var upright = ByteArray(0)
    private val jpeg = ByteArrayOutputStream(128 * 1024)

    @SuppressLint("MissingPermission")
    fun open() {
        try {
            val facing = if (front) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
            val id = manager.cameraIdList.firstOrNull { manager.getCameraCharacteristics(it)[CameraCharacteristics.LENS_FACING] == facing }
                ?: manager.cameraIdList.firstOrNull()
                ?: return fail("This phone has no camera voxlan can use.")
            val about = manager.getCameraCharacteristics(id)
            sensor = about[CameraCharacteristics.SENSOR_ORIENTATION] ?: 0
            // Left alone, it slows down to let in more light.
            speed = about[CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES]?.filter { it.upper == 30 }?.maxByOrNull { it.lower }
            val sizes = about[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP]?.getOutputSizes(ImageFormat.YUV_420_888).orEmpty()
            val size = sizes.filter { it.width * 9 == it.height * 16 }.minByOrNull { abs(it.height - height) } ?: Size(1280, 720)
            upright = ByteArray(size.width * size.height * 3 / 2)
            reader = ImageReader.newInstance(size.width, size.height, ImageFormat.YUV_420_888, 2).apply { setOnImageAvailableListener({ grab() }, handler) }
            manager.openCamera(id, opened, handler)
        } catch (e: Exception) {
            fail("Couldn't open the camera.")
        }
    }

    fun close() {
        closed = true
        handler.post {
            device?.close()
            reader?.close()
            thread.quitSafely()
        }
    }

    private fun fail(why: String) {
        if (!closed) Phone.failed(true, why)
    }

    private val opened = object : CameraDevice.StateCallback() {
        override fun onOpened(d: CameraDevice) {
            if (closed) return d.close()
            device = d
            try {
                @Suppress("DEPRECATION")
                d.createCaptureSession(listOf(reader!!.surface), streaming, handler)
            } catch (e: Exception) {
                fail("Couldn't start the camera.")
            }
        }

        override fun onDisconnected(d: CameraDevice) {
            d.close()
            fail("The camera stopped. Keep voxlan open while filming.")
        }

        override fun onError(d: CameraDevice, error: Int) {
            d.close()
            fail("The camera stopped. Keep voxlan open while filming.")
        }
    }

    private val streaming = object : CameraCaptureSession.StateCallback() {
        override fun onConfigured(session: CameraCaptureSession) {
            if (closed) return
            try {
                // For recording, phones hold frames back to steady the picture.
                val request = session.device.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
                request.addTarget(reader!!.surface)
                request[CaptureRequest.CONTROL_AF_MODE] = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
                request[CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE] = CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF
                request[CaptureRequest.NOISE_REDUCTION_MODE] = CaptureRequest.NOISE_REDUCTION_MODE_FAST
                request[CaptureRequest.EDGE_MODE] = CaptureRequest.EDGE_MODE_FAST
                speed?.let { request[CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE] = it }
                session.setRepeatingRequest(request.build(), null, handler)
            } catch (e: Exception) {
                fail("Couldn't start the camera.")
            }
        }

        override fun onConfigureFailed(session: CameraCaptureSession) = fail("Couldn't start the camera.")
    }

    private fun grab() {
        if (closed) return
        val image = reader?.acquireLatestImage() ?: return
        val (w, h) = image.use {
            val screen = display.rotation * 90
            val turn = if (front) (sensor + screen) % 360 else (sensor - screen + 360) % 360
            val (y, u, v) = it.planes
            Phone.upright(y.buffer, u.buffer, v.buffer, y.rowStride, u.rowStride, u.pixelStride, it.width, it.height, turn, upright)
            if (turn % 180 == 0) it.width to it.height else it.height to it.width
        }
        jpeg.reset()
        YuvImage(upright, ImageFormat.NV21, w, h, null).compressToJpeg(Rect(0, 0, w, h), quality, jpeg)
        Phone.jpeg(jpeg.toByteArray())
    }
}
