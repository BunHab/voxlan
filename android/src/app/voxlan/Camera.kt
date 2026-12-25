package app.voxlan

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.graphics.YuvImage
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraConstrainedHighSpeedCaptureSession
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Display
import android.view.Surface
import java.io.ByteArrayOutputStream
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import kotlin.math.min
import kotlin.math.roundToInt

/** What can change while it films. Same units as `Tuning` in `src/link/mod.rs`. */
class Look(val zoom: Int, val brightness: Int, val focus: Int, val white: Int, val mirror: Boolean, val torch: Boolean, val colors: FloatArray)

/** Pictures [height] tall from one of the phone's cameras, up to [rate] a second, as H.264 if [video] or else JPEGs. */
class Camera(context: Context, private val front: Boolean, private val height: Int, private val quality: Int, private val rate: Int, private var video: Boolean) {
    private val manager = context.getSystemService(CameraManager::class.java)
    private val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
    private val thread = HandlerThread("voxlan-camera", Process.THREAD_PRIORITY_DISPLAY).apply { start() }
    private val handler = Handler(thread.looper)
    private val width = (height * 16 / 9 + 2) / 4 * 4

    private lateinit var about: CameraCharacteristics
    private var shrinker: Shrinker? = null
    private var film: Film? = null
    private var surface: Surface? = null
    private var speed: Range<Int>? = null
    private var device: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var request: CaptureRequest.Builder? = null
    private var look: Look? = null
    /** More than 60 a second is a mode of its own, which not every camera has. */
    private var rush = false
    private var frames = 0
    private var since = 0L
    /** How the screen was held when the film was put in. */
    private var turned = 0
    @Volatile private var closed = false

    private class Slot(size: Int) {
        val picture = ByteArray(size)
        val jpeg = ByteArrayOutputStream(128 * 1024)
    }

    // Squeezing takes the longest, so a few go at once. They still leave in order.
    private val idle by lazy { ArrayBlockingQueue<Slot>(SQUEEZERS + 1).apply { repeat(SQUEEZERS + 1) { add(Slot(width * height * 3 / 2)) } } }
    private val squeezers = Executors.newFixedThreadPool(SQUEEZERS)
    private val mail = Executors.newSingleThreadExecutor()

    fun open() {
        handler.post {
            try {
                if (!closed) start()
            } catch (e: Exception) {
                fail("Couldn't open the camera.")
            }
        }
    }

    fun look(l: Look) {
        handler.post {
            look = l
            shrinker?.show(l)
            try {
                if (!closed) roll()
            } catch (e: Exception) {
                // It's on its way out, or between two modes. Either way there's another one coming.
            }
        }
    }

    private fun Shrinker.show(l: Look) {
        mirror = l.mirror
        colors = l.colors
    }

    @SuppressLint("MissingPermission")
    private fun start() {
        val facing = if (front) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
        val id = manager.cameraIdList.firstOrNull { manager.getCameraCharacteristics(it)[CameraCharacteristics.LENS_FACING] == facing }
            ?: manager.cameraIdList.firstOrNull()
            ?: return fail("This phone has no camera voxlan can use.")
        about = manager.getCameraCharacteristics(id)
        shrinker = Shrinker(width).also {
            look?.let { l -> it.show(l) }
            it.lens.setOnFrameAvailableListener({ grab() }, handler)
            surface = Surface(it.lens)
        }
        rush = rate > 60 && hurry()
        if (!rush) walk()
        manager.openCamera(id, opened, handler)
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
        shrinker!!.lens.setDefaultBufferSize(size.width, size.height)
        this.speed = speed
        val (out, closest) = zooms()
        val can = listOf(
            about[CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE]?.let { it.lower < it.upper } == true,
            !rush && nearest() > 0,
            !rush && (about[CameraCharacteristics.CONTROL_AWB_AVAILABLE_MODES]?.size ?: 0) > 2,
            about[CameraCharacteristics.FLASH_INFO_AVAILABLE] == true,
        )
        Phone.filming(speed?.upper ?: 30, (out * 10).roundToInt(), (closest * 10).roundToInt().coerceAtMost(100), can.foldIndexed(0) { i, all, c -> if (c) all or (1 shl i) else all })
    }

    /** How far out and in it goes. Below one is the wide lens, and phones switch between them by themselves. */
    private fun zooms(): Pair<Float, Float> {
        val whole = if (Build.VERSION.SDK_INT >= 30) about[CameraCharacteristics.CONTROL_ZOOM_RATIO_RANGE] else null
        val closest = whole?.upper ?: about[CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM] ?: 1f
        return (if (rush) 1f else whole?.lower ?: 1f) to closest
    }

    /** In dioptres, so zero is a lens that doesn't move. */
    private fun nearest() = about[CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE] ?: 0f

    private fun CaptureRequest.Builder.show(l: Look) {
        val (out, closest) = zooms()
        val zoom = (l.zoom / 10f).coerceIn(out, closest)
        if (Build.VERSION.SDK_INT >= 30) {
            this[CaptureRequest.CONTROL_ZOOM_RATIO] = zoom
        } else about[CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE]?.let { all ->
            val (w, h) = (all.width() / zoom).toInt() to (all.height() / zoom).toInt()
            this[CaptureRequest.SCALER_CROP_REGION] = Rect((all.width() - w) / 2, (all.height() - h) / 2, (all.width() + w) / 2, (all.height() + h) / 2)
        }
        val step = about[CameraCharacteristics.CONTROL_AE_COMPENSATION_STEP]?.toFloat() ?: 0f
        about[CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE]?.takeIf { step > 0 }?.let {
            this[CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION] = it.clamp((l.brightness / 3f / step).roundToInt())
        }
        val whites = about[CameraCharacteristics.CONTROL_AWB_AVAILABLE_MODES] ?: intArrayOf()
        this[CaptureRequest.CONTROL_AWB_MODE] = WHITES[l.white].takeIf { it in whites } ?: CaptureRequest.CONTROL_AWB_MODE_AUTO
        if (l.focus > 0 && !rush && nearest() > 0) {
            // Even steps look even close up, and the last one is as far as it goes.
            this[CaptureRequest.CONTROL_AF_MODE] = CaptureRequest.CONTROL_AF_MODE_OFF
            this[CaptureRequest.LENS_FOCUS_DISTANCE] = nearest() * (11 - l.focus) / 10f
        } else {
            this[CaptureRequest.CONTROL_AF_MODE] = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
        }
        this[CaptureRequest.FLASH_MODE] = if (l.torch) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF
    }

    /** Films, or carries on with whatever changed. */
    private fun roll() {
        val session = session ?: return
        val request = request ?: return
        look?.let { request.show(it) }
        if (session is CameraConstrainedHighSpeedCaptureSession) {
            session.setRepeatingBurst(session.createHighSpeedRequestList(request.build()), null, handler)
        } else {
            session.setRepeatingRequest(request.build(), null, handler)
        }
    }

    fun close() {
        closed = true
        handler.post {
            device?.close()
            surface?.release()
            dropFilm()
            shrinker?.close()
            squeezers.shutdown()
            mail.shutdown()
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
        session = null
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
                this@Camera.session = session
                this@Camera.request = request
                roll()
            } catch (e: Exception) {
                stumble()
            }
        }

        override fun onConfigureFailed(session: CameraCaptureSession) = stumble()
    }

    private fun grab() {
        val shrinker = shrinker ?: return
        if (closed) return
        shrinker.lens.updateTexImage()
        if (rush && !keepsUp()) return stumble()
        val screen = display.rotation * 90
        // Phones film upright when their screen is, tablets may not.
        val sideways = (about[CameraCharacteristics.SENSOR_ORIENTATION] ?: 90) % 180 == 0
        val (w, h) = if ((screen % 180 == 0) != sideways) height to width else width to height
        if (video) {
            try {
                return film(shrinker, w, h, screen)
            } catch (e: Exception) {
                Log.w("voxlan", "back to JPEGs", e)
                dropFilm()
                video = false
            }
        }
        // All of them still busy: better to skip one than to fall behind.
        val slot = idle.poll() ?: return
        shrinker.shrink(w, h, screen, front, slot.picture)
        val job = squeezers.submit(Callable {
            try {
                slot.jpeg.reset()
                YuvImage(slot.picture, ImageFormat.NV21, w, h, null).compressToJpeg(Rect(0, 0, w, h), quality, slot.jpeg)
                slot.jpeg.toByteArray()
            } finally {
                idle.add(slot)
            }
        })
        mail.execute { Phone.jpeg(job.get()) }
    }

    private fun film(shrinker: Shrinker, w: Int, h: Int, screen: Int) {
        val asked = Phone.asked()
        // Turned pictures are of another size, which takes another one.
        if (turned != screen) dropFilm()
        val film = film ?: Film(w, h, rate, Math.abs(asked)) { handler.post { if (!closed) { dropFilm(); video = false } } }.also {
            film = it
            turned = screen
            shrinker.aim(it.canvas)
        }
        film.heed(asked)
        shrinker.film(film.width, film.height, screen, front)
    }

    private fun dropFilm() {
        val old = film ?: return
        film = null
        shrinker?.aim(null)
        old.close()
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

    private companion object {
        const val SQUEEZERS = 3
        /** In the same order as WHITES in `src/camera/mod.rs`. */
        val WHITES = intArrayOf(
            CaptureRequest.CONTROL_AWB_MODE_AUTO,
            CaptureRequest.CONTROL_AWB_MODE_DAYLIGHT,
            CaptureRequest.CONTROL_AWB_MODE_CLOUDY_DAYLIGHT,
            CaptureRequest.CONTROL_AWB_MODE_INCANDESCENT,
            CaptureRequest.CONTROL_AWB_MODE_FLUORESCENT,
        )
    }
}
