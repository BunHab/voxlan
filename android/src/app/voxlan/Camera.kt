package app.voxlan

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraConstrainedHighSpeedCaptureSession
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.display.DisplayManager
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Range
import android.util.Size
import android.view.Display
import android.view.Surface
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Captures frames [height] tall from one of the phone's cameras, up to [rate] a second, and feeds
 * a modular [VideoEncoder] (hardware zero-copy H.264 by default, or MJPEG fallback).
 */
class Camera(
    context: Context,
    private val front: Boolean,
    private val height: Int,
    private val quality: Int,
    private val rate: Int,
    private val codec: Int,
    private val bitrateBps: Int,
) {
    private val manager = context.getSystemService(CameraManager::class.java)
    private val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
    private val thread = HandlerThread("voxlan-camera", Process.THREAD_PRIORITY_DISPLAY).apply { start() }
    private val handler = Handler(thread.looper)
    private val width = (height * 16 / 9 + 2) / 4 * 4

    private lateinit var about: CameraCharacteristics
    @Volatile private var encoder: VideoEncoder? = null
    private var surface: Surface? = null
    private var speed: Range<Int>? = null
    private var device: CameraDevice? = null
    /** More than 60 a second is a mode of its own, which not every camera has. */
    private var rush = false
    private var frames = 0
    private var since = 0L
    @Volatile private var closed = false

    fun open() {
        handler.post {
            try {
                if (!closed) start()
            } catch (e: Exception) {
                fail("Couldn't open the camera.")
            }
        }
    }

    fun requestKeyFrame() {
        encoder?.requestKeyFrame()
    }

    fun setBitrate(bps: Int) {
        encoder?.setBitrate(bps)
    }

    @SuppressLint("MissingPermission")
    private fun start() {
        val facing = if (front) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
        val id = manager.cameraIdList.firstOrNull { manager.getCameraCharacteristics(it)[CameraCharacteristics.LENS_FACING] == facing }
            ?: manager.cameraIdList.firstOrNull()
            ?: return fail("This phone has no camera voxlan can use.")
        about = manager.getCameraCharacteristics(id)
        val enc = createEncoder()
        encoder = enc
        enc.film.setOnFrameAvailableListener({ grab() }, handler)
        surface = Surface(enc.film)
        rush = rate > 60 && hurry()
        if (!rush) walk()
        manager.openCamera(id, opened, handler)
    }

    private fun createEncoder(): VideoEncoder {
        if (codec == VideoEncoder.CODEC_H264) {
            try {
                return H264Encoder(rate, bitrateBps)
            } catch (_: Exception) {
                // Fall back cleanly if the device's GL/MediaCodec H.264 setup fails.
            }
        }
        return MjpegEncoder(width, height, quality)
    }

    /** Sets up for more than 60 a second, if the camera can. */
    private fun hurry(): Boolean {
        val can = about[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP] ?: return false
        val fast = can.highSpeedVideoFpsRanges.filter { it.upper == rate }.maxByOrNull { it.lower } ?: return false
        val size = fitting(can.getHighSpeedVideoSizesFor(fast).toList()) ?: return false
        use(size, fast)
        return true
    }

    private fun walk() {
        val can = about[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP]
        val sizes = can?.getOutputSizes(SurfaceTexture::class.java).orEmpty().filterNotNull()
        fun most(size: Size): Int {
            val shortest = can?.getOutputMinFrameDuration(SurfaceTexture::class.java, size)?.takeIf { it > 0 } ?: 33_333_333
            return min(rate, (1e9 / shortest).roundToInt())
        }
        val size = fitting(sizes.filter { most(it) >= min(rate, 60) }) ?: fitting(sizes) ?: Size(1280, 720)
        // A fixed rate. Left a choice, it slows down to let in more light.
        val ranges = about[CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES].orEmpty()
        use(size, ranges.filter { it.upper <= most(size) }.maxWithOrNull(compareBy({ it.upper }, { it.lower })))
    }

    /** The smallest that doesn't have to be blown up. */
    private fun fitting(sizes: List<Size>): Size? {
        val wide = sizes.filter { it.width * 9 == it.height * 16 }
        return wide.filter { it.height >= height }.minByOrNull { it.height } ?: wide.maxByOrNull { it.height }
    }

    private fun use(size: Size, speed: Range<Int>?) {
        encoder!!.film.setDefaultBufferSize(size.width, size.height)
        this.speed = speed
        Phone.filming(speed?.upper ?: 30)
    }

    fun close() {
        closed = true
        handler.post {
            device?.close()
            surface?.release()
            encoder?.close()
            encoder = null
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
            film(d)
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

    @Suppress("DEPRECATION")
    private fun film(d: CameraDevice) {
        try {
            val to = listOf(surface!!)
            if (rush) d.createConstrainedHighSpeedCaptureSession(to, streaming, handler) else d.createCaptureSession(to, streaming, handler)
        } catch (e: Exception) {
            stumble()
        }
    }

    /** Back to 60 a second, if it wasn't that already. */
    private fun stumble() {
        val d = device
        if (closed) return
        if (!rush || d == null) return fail("Couldn't start the camera.")
        rush = false
        walk()
        film(d)
    }

    private val streaming = object : CameraCaptureSession.StateCallback() {
        override fun onConfigured(session: CameraCaptureSession) {
            if (closed) return
            try {
                // For recording, phones hold frames back to steady the picture.
                val request = session.device.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
                request.addTarget(surface!!)
                request[CaptureRequest.CONTROL_AF_MODE] = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
                request[CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE] = CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF
                request[CaptureRequest.NOISE_REDUCTION_MODE] = CaptureRequest.NOISE_REDUCTION_MODE_FAST
                request[CaptureRequest.EDGE_MODE] = CaptureRequest.EDGE_MODE_FAST
                speed?.let { request[CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE] = it }
                since = 0
                if (session is CameraConstrainedHighSpeedCaptureSession) {
                    session.setRepeatingBurst(session.createHighSpeedRequestList(request.build()), null, handler)
                } else {
                    session.setRepeatingRequest(request.build(), null, handler)
                }
            } catch (e: Exception) {
                stumble()
            }
        }

        override fun onConfigureFailed(session: CameraCaptureSession) = stumble()
    }

    private fun grab() {
        val enc = encoder ?: return
        if (closed) return
        enc.film.updateTexImage()
        if (rush && !keepsUp()) return stumble()
        val screen = display.rotation * 90
        // Phones film upright when their screen is, tablets may not.
        val sideways = (about[CameraCharacteristics.SENSOR_ORIENTATION] ?: 90) % 180 == 0
        val (w, h) = if ((screen % 180 == 0) != sideways) height to width else width to height
        val ts = enc.film.timestamp.takeIf { it > 0 } ?: SystemClock.elapsedRealtimeNanos()
        try {
            enc.onFrame(w, h, screen, front, ts)
        } catch (_: Exception) {
            fail("Couldn't encode camera video.")
        }
    }

    /** Some phones promise 120 a second, then hand over fewer than they would have at 60. */
    private fun keepsUp(): Boolean {
        val now = SystemClock.elapsedRealtime()
        if (since == 0L) {
            since = now
            frames = 0
        }
        frames++
        if (now - since < 3000) return true
        val fine = frames >= 3 * 70
        since = now
        frames = 0
        return fine
    }
}
