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
import android.media.Image
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.view.Display
import java.io.ByteArrayOutputStream

/** 720p from one of the phone's cameras, turned upright and squeezed to JPEG. */
class Camera(context: Context, private val front: Boolean) {
    private val manager = context.getSystemService(CameraManager::class.java)
    private val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
    private val thread = HandlerThread("voxlan-camera").apply { start() }
    private val handler = Handler(thread.looper)
    private val reader = ImageReader.newInstance(WIDTH, HEIGHT, ImageFormat.YUV_420_888, 2)
    private var device: CameraDevice? = null
    private var sensor = 0
    @Volatile private var closed = false

    private var upright = ByteArray(WIDTH * HEIGHT * 3 / 2)
    private var luma = ByteArray(0)
    private var chroma = ByteArray(0)
    private val jpeg = ByteArrayOutputStream(128 * 1024)

    @SuppressLint("MissingPermission")
    fun open() {
        try {
            val facing = if (front) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
            val id = manager.cameraIdList.firstOrNull { manager.getCameraCharacteristics(it)[CameraCharacteristics.LENS_FACING] == facing }
                ?: manager.cameraIdList.firstOrNull()
                ?: return fail("This phone has no camera voxlan can use.")
            sensor = manager.getCameraCharacteristics(id)[CameraCharacteristics.SENSOR_ORIENTATION] ?: 0
            reader.setOnImageAvailableListener({ grab() }, handler)
            manager.openCamera(id, opened, handler)
        } catch (e: Exception) {
            fail("Couldn't open the camera.")
        }
    }

    fun close() {
        closed = true
        handler.post {
            device?.close()
            reader.close()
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
                d.createCaptureSession(listOf(reader.surface), streaming, handler)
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
                val request = session.device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
                request.addTarget(reader.surface)
                request[CaptureRequest.CONTROL_AF_MODE] = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
                session.setRepeatingRequest(request.build(), null, handler)
            } catch (e: Exception) {
                fail("Couldn't start the camera.")
            }
        }

        override fun onConfigureFailed(session: CameraCaptureSession) = fail("Couldn't start the camera.")
    }

    private fun grab() {
        if (closed) return
        val image = reader.acquireLatestImage() ?: return
        val turn = image.use {
            val screen = display.rotation * 90
            val turn = if (front) (sensor + screen) % 360 else (sensor - screen + 360) % 360
            turnUpright(it, turn)
            turn
        }
        val (w, h) = if (turn % 180 == 0) WIDTH to HEIGHT else HEIGHT to WIDTH
        jpeg.reset()
        YuvImage(upright, ImageFormat.NV21, w, h, null).compressToJpeg(Rect(0, 0, w, h), 60, jpeg)
        // Waits while the network catches up. Newer frames replace older ones in the meantime.
        Phone.jpeg(jpeg.toByteArray())
    }

    /** Copies the frame into [upright] as NV21, rotating on the way so it's only touched once. */
    private fun turnUpright(image: Image, turn: Int) {
        val (y, u, v) = image.planes
        luma = y.buffer.let { b -> luma.fit(b.remaining()).also { b.get(it, 0, b.remaining()) } }
        rotate(WIDTH, HEIGHT, turn, 0, 1) { sx, sy, at -> upright[at] = luma[sy * y.rowStride + sx * y.pixelStride] }

        val vs = v.buffer.remaining()
        val us = u.buffer.remaining()
        chroma = chroma.fit(vs + us)
        v.buffer.get(chroma, 0, vs)
        u.buffer.get(chroma, vs, us)
        rotate(WIDTH / 2, HEIGHT / 2, turn, WIDTH * HEIGHT, 2) { sx, sy, at ->
            upright[at] = chroma[sy * v.rowStride + sx * v.pixelStride]
            upright[at + 1] = chroma[vs + sy * u.rowStride + sx * u.pixelStride]
        }
    }

    private fun ByteArray.fit(n: Int) = if (size >= n) this else ByteArray(n)

    /** Visits every output pixel in order, with where it comes from in a [w] by [h] source. */
    private inline fun rotate(w: Int, h: Int, turn: Int, start: Int, step: Int, put: (Int, Int, Int) -> Unit) {
        val outW = if (turn % 180 == 0) w else h
        val outH = if (turn % 180 == 0) h else w
        var at = start
        for (oy in 0 until outH) {
            for (ox in 0 until outW) {
                when (turn) {
                    90 -> put(oy, h - 1 - ox, at)
                    180 -> put(w - 1 - ox, h - 1 - oy, at)
                    270 -> put(w - 1 - oy, ox, at)
                    else -> put(ox, oy, at)
                }
                at += step
            }
        }
    }

    private companion object {
        const val WIDTH = 1280
        const val HEIGHT = 720
    }
}
