package app.voxlan

import android.Manifest.permission.CAMERA
import android.Manifest.permission.POST_NOTIFICATIONS
import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import java.io.IOException
import java.lang.ref.WeakReference
import java.net.HttpURLConnection
import java.net.URL
import kotlin.system.exitProcess

/** What `src/android.rs` talks to. Its calls come from any thread and get moved to the main one. */
object Phone {
    const val ASK_MIC = 7001
    const val ASK_CAMERA = 7002

    private val main = Handler(Looper.getMainLooper())
    private lateinit var app: Context
    private var activity = WeakReference<Activity>(null)
    var wantsMic = false
        private set
    private var wantsCamera: (() -> Camera)? = null
    private var camera: Camera? = null
    private var look: Look? = null
    /** Milliseconds voxlan stays open from here, unless something happens. Negative is forever. */
    var quitIn = -1L
        private set
    private val quit = Runnable { quit() }

    @JvmStatic private external fun attach(dir: String, name: String)
    @JvmStatic external fun audio(samples: FloatArray, len: Int)
    /** Zero if there's no such thing on this phone. */
    @JvmStatic external fun openStream(): Long
    /** Counts up while sound comes in. Negative once the stream is dead. */
    @JvmStatic external fun streamed(stream: Long): Int
    @JvmStatic external fun closeStream(stream: Long)
    @JvmStatic external fun jpeg(frame: ByteArray)
    /** H.264. [key] if it stands alone, [age] in microseconds. */
    @JvmStatic external fun film(data: ByteArray, key: Boolean, age: Int)
    /** Bits a second. Negative if the next picture should stand alone. */
    @JvmStatic external fun asked(): Int
    /** What the camera settled on: pictures a second, how far it zooms in tenths, and a bit each for light, focus, white and lamp. */
    @JvmStatic external fun filming(rate: Int, out: Int, closest: Int, can: Int)
    @JvmStatic external fun failed(camera: Boolean, why: String)

    fun open(a: Activity) {
        app = a.applicationContext
        activity = WeakReference(a)
        System.loadLibrary("voxlan")
        val name = Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
        attach(app.filesDir.path, name ?: Build.MODEL)
    }

    @JvmStatic fun startMic() = post {
        wantsMic = true
        if (allowed(RECORD_AUDIO, ASK_MIC)) runMic()
    }

    @JvmStatic fun stopMic() = post {
        wantsMic = false
        MicService.current?.listen(false)
    }

    @JvmStatic fun startCamera(front: Boolean, height: Int, quality: Int, rate: Int, video: Boolean) = post {
        wantsCamera = { Camera(app, front, height, quality, rate, video) }
        if (allowed(CAMERA, ASK_CAMERA)) runCamera()
    }

    @JvmStatic fun look(zoom: Int, brightness: Int, focus: Int, white: Int, mirror: Boolean, torch: Boolean, colors: FloatArray) = post {
        look = Look(zoom, brightness, focus, white, mirror, torch, colors).also { camera?.look(it) }
    }

    @JvmStatic fun stopCamera() = post {
        wantsCamera = null
        camera?.close()
        camera = null
    }

    @JvmStatic fun quitIn(limit: Long) = post {
        quitIn = limit
        stay()
        MicService.current?.rest()
    }

    /** How full it is, plus 256 while it's charging. Negative if there's no telling. Only asked now and then, as listening would wake the phone for every change. */
    @JvmStatic fun battery(): Int {
        val battery = app.getSystemService(BatteryManager::class.java)
        val percent = battery.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY)
        // isCharging can take 15 minutes to notice the charger.
        val status = battery.getIntProperty(BatteryManager.BATTERY_PROPERTY_STATUS)
        val charging = status == BatteryManager.BATTERY_STATUS_CHARGING || status == BatteryManager.BATTERY_STATUS_FULL
        return if (percent in 0..100) percent + (if (charging) 256 else 0) else -1
    }

    /** Not on the main thread. Empty if there's no telling. */
    @JvmStatic fun leadsTo(url: String): String = try {
        val c = URL(url).openConnection() as HttpURLConnection
        c.instanceFollowRedirects = false
        c.connectTimeout = 15_000
        c.readTimeout = 15_000
        try { c.getHeaderField("Location") ?: "" } finally { c.disconnect() }
    } catch (e: IOException) {
        ""
    }

    /** Someone is using the app, or it just lost its computer: start counting from here. */
    fun stay() {
        main.removeCallbacks(quit)
        if (quitIn >= 0) main.postDelayed(quit, quitIn)
    }

    private fun quit() {
        // Still reading Android's questions.
        if (app.checkSelfPermission(RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) return stay()
        activity.get()?.finishAndRemoveTask()
        MicService.current?.quit() ?: exitProcess(0)
    }

    /** The app is on screen, which is the one time Android lets a microphone service start. */
    fun shown() {
        stay()
        if (app.checkSelfPermission(RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) runMic() else answered(ASK_MIC, false)
    }

    fun hidden() {
        MicService.current?.rest()
    }

    fun answered(request: Int, granted: Boolean) {
        stay()
        when (request) {
            ASK_MIC -> if (granted) runMic() else if (wantsMic) failed(false, "voxlan can't hear you without the microphone permission.")
            ASK_CAMERA -> if (granted) runCamera() else if (wantsCamera != null) failed(true, "The camera permission is off.")
        }
    }

    private fun runMic() {
        MicService.current?.let { return it.listen(wantsMic) }
        try {
            app.startForegroundService(Intent(app, MicService::class.java))
            askToStayAwake()
        } catch (e: RuntimeException) {
            // Android won't let an app start listening from the background.
            failed(false, "Open voxlan on the phone to turn the microphone on.")
        }
    }

    /** Some phones stop even a running mic after a while with the screen off, unless told not to. Asks once. */
    @SuppressLint("BatteryLife")
    private fun askToStayAwake() {
        val a = activity.get() ?: return
        val asked = app.getSharedPreferences("voxlan", Context.MODE_PRIVATE)
        if (asked.getBoolean("battery", false)) return
        if (app.getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(app.packageName)) return
        asked.edit().putBoolean("battery", true).apply()
        try {
            a.startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:${app.packageName}")))
        } catch (e: ActivityNotFoundException) {
            // Not every phone has this screen.
        }
    }

    private fun runCamera() {
        val make = wantsCamera ?: return
        camera?.close()
        camera = make().also { c ->
            look?.let(c::look)
            c.open()
        }
    }

    private fun allowed(permission: String, request: Int): Boolean {
        if (app.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) return true
        val a = activity.get()
        // Asking about notifications along the way: that's where the Quit button lives.
        val ask = if (request == ASK_MIC && Build.VERSION.SDK_INT >= 33) arrayOf(permission, POST_NOTIFICATIONS) else arrayOf(permission)
        if (a == null) answered(request, false) else a.requestPermissions(ask, request)
        return false
    }

    private fun post(f: () -> Unit) {
        main.post(f)
    }
}
